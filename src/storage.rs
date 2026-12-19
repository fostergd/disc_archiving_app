//! Project-level storage choices. No process-wide TEMP/TMP mutation.
use anyhow::{bail,Context,Result};
use serde::{Deserialize,Serialize};
use std::{cell::RefCell,path::{Path,PathBuf},process::Command};

#[derive(Debug,Clone,Default,PartialEq,Eq,Serialize,Deserialize)]
#[serde(default)]
pub struct Settings{
    pub scratch:Option<PathBuf>,
    pub image_output:Option<PathBuf>,
}
impl Settings{
    // A saved project may be reopened on another machine. Check path shape
    // here, but defer availability to the operation that needs the directory.
    pub fn validate(&self)->Result<()>{
        for p in [&self.scratch,&self.image_output].into_iter().flatten(){
            if !p.is_absolute(){bail!("Storage directories must be absolute paths");}
        }
        Ok(())
    }
}
thread_local!{static CURRENT:RefCell<Settings>=RefCell::new(Settings::default());}
pub fn current()->Settings{CURRENT.with(|s|s.borrow().clone())}
pub fn scoped<T>(settings:Settings,f:impl FnOnce()->Result<T>)->Result<T>{
    settings.validate()?;
    struct Restore(Option<Settings>);
    impl Drop for Restore{
        fn drop(&mut self){if let Some(old)=self.0.take(){CURRENT.with(|s|*s.borrow_mut()=old);}}
    }
    let _restore=Restore(Some(CURRENT.with(|s|s.replace(settings))));
    f()
}
pub fn directory(path:&Path)->Result<PathBuf>{
    let p=crate::progress::io_boundary(||path.canonicalize())?.with_context(||format!("Storage folder unavailable: {}",path.display()))?;
    if !crate::progress::io_boundary(||std::fs::metadata(&p))?.map(|m|m.is_dir()).unwrap_or(false){bail!("Storage path is not a folder: {}",p.display());}
    Ok(p)
}
pub fn scratch_root(fallback:&Path)->Result<PathBuf>{
    directory(current().scratch.as_deref().unwrap_or(fallback))
}
pub fn helper_temp(prefix:&str)->Result<tempfile::TempDir>{
    let root=scratch_root(&std::env::temp_dir())?;
    tempfile::Builder::new().prefix(prefix).tempdir_in(&root).with_context(||format!("Cannot create private work folder under {}",root.display()))
}
// Windows PowerShell 5.1 Add-Type uses .NET Framework temporary paths,
// which reject the verbatim prefix returned by Rust canonicalize.
// Keep native filesystem paths unchanged; translate only helper boundaries.
pub(crate) fn legacy_helper_path(path:&Path)->PathBuf{
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt,OsStringExt};
        let wide:Vec<u16>=path.as_os_str().encode_wide().collect();
        let prefix:Vec<u16>=r"\\?\".encode_utf16().collect();
        let unc:Vec<u16>=r"\\?\UNC\".encode_utf16().collect();
        if wide.starts_with(&unc){
            let mut normal=vec![92,92];
            normal.extend_from_slice(&wide[unc.len()..]);
            return PathBuf::from(std::ffi::OsString::from_wide(&normal));
        }
        if wide.starts_with(&prefix) && wide.get(5)==Some(&58) && wide.get(6)==Some(&92){
            return PathBuf::from(std::ffi::OsString::from_wide(&wide[prefix.len()..]));
        }
    }
    path.to_path_buf()
}
pub fn helper_env<'a>(command:&'a mut Command,work:&Path)->&'a mut Command{
    let work=legacy_helper_path(work);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flash for GUI-launched helpers.
        // Stdout/stderr pipes, exit status and existing verification remain intact.
        command.creation_flags(0x08000000);
    }
    command.env("TEMP",&work).env("TMP",&work)
}

#[cfg(windows)]
pub fn free_bytes(path:&Path)->Result<u64>{
    use std::os::windows::ffi::OsStrExt;
    #[link(name="kernel32")]
    extern "system"{fn GetDiskFreeSpaceExW(path:*const u16,available:*mut u64,total:*mut u64,free:*mut u64)->i32;}
    let p=directory(path)?;
    let wide:Vec<u16>=p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available=0u64;
    // Directory is canonicalized; API reports free bytes available to caller,
    // including filesystem quotas. Other processes can still consume space.
    crate::progress::io_boundary(||{
        let ok=unsafe{GetDiskFreeSpaceExW(wide.as_ptr(),&mut available,std::ptr::null_mut(),std::ptr::null_mut())};
        if ok==0{Err(std::io::Error::last_os_error())}else{Ok(())}
    })?.context("Querying available storage")?;
    Ok(available)
}
#[cfg(not(windows))]
pub fn free_bytes(_path:&Path)->Result<u64>{bail!("Storage space discovery requires Windows")}
#[cfg(windows)]
fn volume_root(path:&Path)->Result<Vec<u16>>{
    use std::os::windows::ffi::OsStrExt;
    #[link(name="kernel32")]
    extern "system"{fn GetVolumePathNameW(path:*const u16,root:*mut u16,len:u32)->i32;}
    let p=directory(path)?;
    let wide:Vec<u16>=p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut root=vec![0u16;32768];
    crate::progress::io_boundary(||{
        let ok=unsafe{GetVolumePathNameW(wide.as_ptr(),root.as_mut_ptr(),root.len() as u32)};
        if ok==0{Err(std::io::Error::last_os_error())}else{Ok(())}
    })?.context("Identifying storage volume")?;
    root.truncate(root.iter().position(|&v|v==0).context("Invalid volume root")?);
    Ok(root)
}
#[cfg(windows)]
pub fn same_volume(a:&Path,b:&Path)->Result<bool>{
    use std::os::windows::ffi::OsStringExt;
    let a=std::ffi::OsString::from_wide(&volume_root(a)?);
    let b=std::ffi::OsString::from_wide(&volume_root(b)?);
    Ok(a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()))
}
pub fn requirements(payload:u64,image_limit:u64,shared:bool)->Result<(u64,u64)>{
    // Allow a full image-sized IMAPI stash in addition to staged payload.
    // The final ISO is generated alongside its destination for no-clobber hard linking.
    let scratch=payload.checked_add(image_limit).context("Storage requirement overflow")?;
    if shared{Ok((scratch.checked_add(image_limit).context("Storage requirement overflow")?,0))}
    else{Ok((scratch,image_limit))}
}
#[cfg(windows)]
pub fn check_image_space(scratch:&Path,output:&Path,payload:u64,image_limit:u64)->Result<()>{
    let (a,b)=requirements(payload,image_limit,same_volume(scratch,output)?)?;
    let free=free_bytes(scratch)?;
    if free<a{bail!("Insufficient space at {}: {} bytes available, conservative requirement {} bytes",scratch.display(),free,a);}
    if b>0{
        let free=free_bytes(output)?;
        if free<b{bail!("Insufficient image output space at {}: {} bytes available, requirement {} bytes",output.display(),free,b);}
    }
    Ok(())
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn scoped_settings_restore_and_isolate(){
        let d=tempfile::tempdir().unwrap();
        let settings=Settings{scratch:Some(d.path().canonicalize().unwrap()),image_output:None};
        let old=current();
        scoped(settings.clone(),||{
            assert_eq!(current(),settings);
            let child=std::thread::spawn(current).join().unwrap();
            assert_eq!(child,Settings::default());
            let t=helper_temp("das-test-")?;
            assert_eq!(t.path().parent().unwrap().canonicalize()?,d.path().canonicalize()?);
            assert!(scoped(Settings::default(),||->Result<()>{bail!("fixture")}).is_err());
            assert_eq!(current(),settings);
            Ok(())
        }).unwrap();
        assert_eq!(current(),old);
        assert!(Settings{scratch:Some("relative".into()),image_output:None}.validate().is_err());
    }
    #[cfg(windows)]
    #[test]fn helper_paths_use_legacy_drive_and_unc_syntax(){
        assert_eq!(legacy_helper_path(Path::new(r"\\?\C:\scratch\work")),PathBuf::from(r"C:\scratch\work"));
        assert_eq!(legacy_helper_path(Path::new(r"\\?\UNC\server\share\work")),PathBuf::from(r"\\server\share\work"));
        let d=tempfile::tempdir().unwrap();
        let canonical=d.path().canonicalize().unwrap();
        let mut cmd=Command::new("powershell.exe");
        helper_env(&mut cmd,&canonical);
        let env=cmd.get_envs().find(|(k,_)|*k=="TEMP").unwrap().1.unwrap();
        assert_eq!(Path::new(env).canonicalize().unwrap(),canonical);
        assert!(!env.to_string_lossy().starts_with(r"\\?\"));
    }
    #[test]fn storage_requirements_checked(){
        assert_eq!(requirements(10,20,false).unwrap(),(30,20));
        assert_eq!(requirements(10,20,true).unwrap(),(50,0));
        assert!(requirements(u64::MAX,1,true).is_err());
    }
    #[cfg(windows)]
    #[test]fn windows_space_probe_cancellation_and_errors(){
        use std::sync::{Arc,atomic::AtomicBool};
        let d=tempfile::tempdir().unwrap();
        let missing=d.path().join("missing");
        crate::progress::cancellable(Arc::new(AtomicBool::new(true)),||{
            assert!(free_bytes(d.path()).unwrap_err().to_string().contains("cancelled"));
            assert!(same_volume(d.path(),d.path()).unwrap_err().to_string().contains("cancelled"));
        });
        crate::progress::cancellable(Arc::new(AtomicBool::new(false)),||{
            assert!(free_bytes(d.path()).unwrap()>0);
            assert!(same_volume(d.path(),d.path()).unwrap());
            assert!(free_bytes(&missing).unwrap_err().to_string().contains("Storage folder unavailable"));
        });
    }
    #[cfg(windows)]
    #[test]fn windows_space_probe(){
        let d=tempfile::tempdir().unwrap();
        assert!(free_bytes(d.path()).unwrap()>0);
        assert!(same_volume(d.path(),d.path()).unwrap());
        assert!(check_image_space(d.path(),d.path(),u64::MAX,1).is_err());
    }
}
