//! Desktop file identities. Formats remain JSON or SQLite; readers validate
//! contents independently of extension. CLI explicit output paths are unchanged.
use anyhow::{bail,Context,Result};
use std::path::{Path,PathBuf};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Kind{Project,Inventory,Plan,Manifest,Batch,Catalog,Journal}
impl Kind{
    pub const ALL:[Self;7]=[Self::Project,Self::Inventory,Self::Plan,Self::Manifest,Self::Batch,Self::Catalog,Self::Journal];
    pub fn suffix(self)->&'static str{
        match self{Self::Project=>"das",Self::Inventory=>"dai",Self::Plan=>"dap",Self::Manifest=>"dam",Self::Batch=>"dab",Self::Catalog=>"dac",Self::Journal=>"daj"}
    }
    pub fn format(self)->&'static str{match self{Self::Catalog|Self::Journal=>"sqlite",_=>"json"}}
    pub fn normalize(self,path:&Path)->Result<PathBuf>{
        // Path::file_name ignores trailing separators and final "." components.
        // A directory-shaped input must not be silently rewritten as a sibling file.
        if path.as_os_str().as_encoded_bytes().last().is_some_and(|b|matches!(*b,b'/'|b'\\'|b'.'|b' ')){
            bail!("Choose an explicit filename without a trailing separator, space or period");
        }
        let name=path.file_name().context("Choose a filename")?;
        // Win32 may strip terminal ASCII spaces and dots. Do not turn
        // an ambiguous typed filename into a different archive identity,
        // or allow a foreign type suffix to hide behind those characters.
        if name.as_encoded_bytes().last().is_some_and(|b|matches!(*b,b' '|b'.')){
            bail!("Filename must not end with a space or period");
        }
        // Windows device names remain reserved even with an extension.
        // Check the original basename before normalizing its typed suffix.
        let text=name.to_string_lossy();
        if text.chars().any(|c|c.is_ascii_control()||"<>:\"/\\|?*".contains(c)){
            bail!("Filename contains an unsupported Windows character");
        }
        let device=text.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
        if ["CON","PRN","AUX","NUL","CONIN$","CONOUT$"].contains(&device.as_str())
            ||device.strip_prefix("COM").or_else(||device.strip_prefix("LPT"))
                .is_some_and(|n|["1","2","3","4","5","6","7","8","9","¹","²","³"].contains(&n)){
            bail!("Filename uses a reserved Windows device name");
        }
        let mut stem=Path::new(name);
        while let Some(ext)=stem.extension(){
            if Self::ALL.iter().any(|k|*k!=self&&ext.eq_ignore_ascii_case(k.suffix())){
                bail!("Filename belongs to a different Disc Archive file type");
            }
            if ext.eq_ignore_ascii_case(self.suffix())||ext.eq_ignore_ascii_case(self.format())||
                (self.format()=="sqlite"&&ext.eq_ignore_ascii_case("db")){
                stem=Path::new(stem.file_stem().context("Invalid filename")?);
            }else{break;}
        }
        let mut name=stem.as_os_str().to_os_string();
        if name.is_empty(){bail!("Choose a filename");}
        name.push(format!(".{}.{}",self.format(),self.suffix()));
        // Validate the generated component, not the full path. Adding a
        // typed suffix can exceed the conventional Windows 255-WCHAR
        // component limit even when the original filename fits.
        #[cfg(windows)]
        let units={
            use std::os::windows::ffi::OsStrExt;
            name.as_os_str().encode_wide().count()
        };
        #[cfg(not(windows))]
        let units=name.to_string_lossy().encode_utf16().count();
        if units>255{
            bail!("Typed filename exceeds 255 UTF-16 units after adding its archive suffix; choose a shorter filename");
        }
        Ok(path.with_file_name(name))
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn ambiguous_terminal_characters_cannot_hide_typed_file_identity(){
        for kind in Kind::ALL{
            for other in Kind::ALL{
                for ending in ["."," ",". "," .","..."]{
                    let name=format!("archive.{}.{}{}",other.format(),other.suffix().to_ascii_uppercase(),ending);
                    assert!(kind.normalize(&Path::new("folder").join(&name)).is_err(),"{kind:?}: {name}");
                }
            }
            for name in ["archive.","archive ","archive.v2. "]{
                assert!(kind.normalize(Path::new(name)).is_err(),"{kind:?}: {name}");
            }
            let expected=PathBuf::from(format!("folder/音楽 archive.v2.{}.{}",kind.format(),kind.suffix()));
            assert_eq!(kind.normalize(Path::new("folder/音楽 archive.v2")).unwrap(),expected);
            assert_eq!(kind.normalize(&expected).unwrap(),expected);
        }
    }
    #[test]fn typed_filenames_reject_windows_devices_and_streams(){
        for kind in Kind::ALL{
            for base in ["CON","prn","Aux","nul","CONIN$","conout$","COM1","com9","LPT1","lpt9","COM¹","LPT²","COM³","NUL "]{
                for suffix in ["".to_owned(),".txt".to_owned(),format!(".{}.{}",kind.format(),kind.suffix())]{
                    let name=format!("{base}{suffix}");
                    assert!(kind.normalize(&Path::new("folder").join(&name)).is_err(),"{kind:?}: {name}");
                }
            }
            for name in ["archive:stream","archive?.txt","archive*.txt","archive|name","archive<name","archive>name","archive\"name","archive\u{0001}name"]{
                assert!(kind.normalize(&Path::new("folder").join(name)).is_err(),"{kind:?}: {name:?}");
            }
            for name in ["CONcert","COM10","LPT0","音楽 archive.v2","auxiliary"]{
                let expected=PathBuf::from(format!("folder/{name}.{}.{}",kind.format(),kind.suffix()));
                assert_eq!(kind.normalize(&Path::new("folder").join(name)).unwrap(),expected);
            }
        }
    }
    #[test]fn directory_shaped_typed_destinations_are_not_rewritten(){
        for kind in Kind::ALL{
            for name in ["folder/archive/","folder/archive/.","folder/archive//","folder/archive\\","folder/archive\\.","folder/archive.json/","folder/archive.json/."]{
                assert!(kind.normalize(Path::new(name)).is_err(),"{kind:?}: {name}");
            }
            let expected=PathBuf::from(format!("folder/archive.v2.{}.{}",kind.format(),kind.suffix()));
            assert_eq!(kind.normalize(Path::new("folder/archive.v2")).unwrap(),expected);
            assert_eq!(kind.normalize(Path::new("folder/./archive.v2")).unwrap(),expected);
        }
    }
    #[test]fn typed_filename_limit_counts_final_utf16_component_not_full_path(){
        let folder=PathBuf::from("long-directory".repeat(10)).join("another-directory".repeat(10));
        for kind in Kind::ALL{
            let suffix=format!(".{}.{}",kind.format(),kind.suffix());
            let budget=255-suffix.encode_utf16().count();
            for base in ["a".repeat(budget),format!("{}{}","音".repeat(budget-2),"😀")]{
                let expected=folder.join(format!("{base}{suffix}"));
                assert_eq!(expected.file_name().unwrap().to_string_lossy().encode_utf16().count(),255);
                assert!(expected.as_os_str().to_string_lossy().encode_utf16().count()>260);
                assert_eq!(kind.normalize(&folder.join(&base)).unwrap(),expected);
                assert_eq!(kind.normalize(&expected).unwrap(),expected);
                // Repeated typed suffixes are removed before applying the limit.
                assert_eq!(kind.normalize(&folder.join(format!("{base}{suffix}{suffix}"))).unwrap(),expected);
                for over in [format!("{base}a"),format!("{base}😀")]{
                    assert!(kind.normalize(&folder.join(&over)).unwrap_err().to_string().contains("255 UTF-16"),"{kind:?}: {over}");
                }
            }
        }
    }
    #[test]fn distinct_suffixes_and_normalization(){
        let mut suffixes=std::collections::HashSet::new();
        for kind in Kind::ALL{
            assert!(suffixes.insert(kind.suffix()));
            let expected=PathBuf::from(format!("folder/archive.{}.{}",kind.format(),kind.suffix()));
            for name in ["archive".to_owned(),format!("archive.{}",kind.format()),format!("archive.{}",kind.suffix()),format!("archive.{}.{}",kind.format(),kind.suffix()),format!("archive.{}.{}",kind.suffix(),kind.format())]{
                assert_eq!(kind.normalize(&Path::new("folder").join(name)).unwrap(),expected);
            }
        }
        assert!(Kind::Plan.normalize(Path::new("archive.json.das")).is_err());
        assert_eq!(Kind::Journal.normalize(Path::new("jobs.db")).unwrap(),PathBuf::from("jobs.sqlite.daj"));
        assert_eq!(Kind::Inventory.normalize(Path::new("archive.v2.json")).unwrap(),PathBuf::from("archive.v2.json.dai"));
    }
}
