//! Selected-file diagnostics. Never records a whole-disc verification result.
use anyhow::{bail,Context,Result};
use serde::{Serialize,Deserialize};
use std::{path::Path,io::Read};
use sha2::{Digest,Sha256};
use crate::image::PreparedFile;

#[derive(Debug,Serialize,Deserialize)]
pub struct Observation{
    pub status:String,pub bytes:Option<u64>,pub sha256:Option<String>,pub detail:Option<String>,
}
impl Observation{
    fn failed(status:&str,detail:impl ToString)->Self{
        Self{status:status.into(),bytes:None,sha256:None,detail:Some(detail.to_string())}
    }
    fn measured(bytes:u64,hash:String,f:&PreparedFile)->Self{
        let status=if bytes!=f.bytes{"size_mismatch"}else if !hash.eq_ignore_ascii_case(&f.sha256){"checksum_mismatch"}else{"matches_manifest"};
        Self{status:status.into(),bytes:Some(bytes),sha256:Some(hash),detail:None}
    }
}
#[derive(Debug,Serialize)]
pub struct Report{
    pub attempt:i64,pub disc:String,pub archive:String,pub expected_bytes:u64,pub expected_sha256:String,
    pub source:Observation,pub image:Observation,pub physical:Observation,
}
fn source_observation(f:&PreparedFile)->Observation{
    let result=(||->Result<(u64,String)>{
        let mut opts=std::fs::OpenOptions::new();opts.read(true);
        #[cfg(windows)]
        {use std::os::windows::fs::OpenOptionsExt;opts.share_mode(1);}
        let mut file=opts.open(&f.source)?;
        let meta=file.metadata()?;
        if !meta.is_file(){bail!("Source is not a regular file");}
        let mut h=Sha256::new();let mut bytes=0u64;let mut buffer=vec![0u8;1024*1024];
        crate::progress::report("Checking selected source file",0,Some(meta.len()),crate::progress::Unit::Bytes);
        loop{let n=file.read(&mut buffer)?;if n==0{break;}h.update(&buffer[..n]);bytes+=n as u64;
            crate::progress::report("Checking selected source file",bytes,Some(meta.len()),crate::progress::Unit::Bytes);}
        let after=file.metadata()?;
        if bytes!=meta.len()||after.len()!=meta.len()||after.modified()?!=meta.modified()?{bail!("Source changed during selected-file read");}
        Ok((bytes,format!("{:x}",h.finalize())))
    })();
    match result{
        Ok((bytes,h))=>Observation::measured(bytes,h,f),
        Err(e)=>{let missing=e.downcast_ref::<std::io::Error>().is_some_and(|e|e.kind()==std::io::ErrorKind::NotFound);
            Observation::failed(if missing{"missing"}else{"read_error"},format!("{e:#}"))}
    }
}
#[cfg(windows)]
fn helper(mode:&str,target:&str,label:&str,f:&PreparedFile)->Observation{
    let result=(||->Result<Observation>{
        let work=crate::storage::helper_temp("das-targeted-")?;
        let script=work.path().join("targeted.ps1");let input=work.path().join("input.json");
        std::fs::write(&script,include_str!("imapi_targeted.ps1"))?;
        std::fs::write(&input,serde_json::to_vec(&serde_json::json!({"label":label,"archive":f.archive}))?)?;
        crate::progress::stage(if mode=="image"{"Checking selected ISO file"}else{"Checking selected disc file"});
        let out=crate::storage::helper_env(&mut std::process::Command::new("powershell.exe"),work.path())
            .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
            .arg(script).env("DAS_TARGET_MODE",mode).env("DAS_TARGET_VALUE",target).env("DAS_TARGET_INPUT",input)
            .output().context("Starting selected-file verifier")?;
        if !out.status.success(){bail!("Selected-file verification failed: {}",String::from_utf8_lossy(&out.stderr));}
        let measured:Observation=serde_json::from_slice(&out.stdout).context("Invalid selected-file helper output")?;
        match (measured.status.as_str(),measured.bytes,measured.sha256.as_ref()){
            ("measured",Some(bytes),Some(hash)) if hash.len()==64&&hash.bytes().all(|b|b.is_ascii_hexdigit())=>Ok(Observation::measured(bytes,hash.clone(),f)),
            ("missing"|"read_error",None,None)=>Ok(measured),
            _=>bail!("Invalid selected-file observation"),
        }
    })();
    result.unwrap_or_else(|e|Observation::failed("read_error",format!("{e:#}")))
}
#[cfg(windows)]
pub(crate) fn image_observation(path:&Path,label:&str,f:&PreparedFile)->Observation{
    use std::os::windows::fs::OpenOptionsExt;
    let result=(||->Result<Observation>{
        let path=path.canonicalize()?;
        let _guard=std::fs::OpenOptions::new().read(true).share_mode(1).open(&path)?;
        let target=path.to_str().context("Non-Unicode image path")?;
        Ok(helper("image",target,label,f))
    })();
    match result{Ok(o)=>o,Err(e)=>Observation::failed(if e.downcast_ref::<std::io::Error>().is_some_and(|e|e.kind()==std::io::ErrorKind::NotFound){"missing"}else{"read_error"},format!("{e:#}"))}
}
#[cfg(not(windows))]
fn image_observation(_path:&Path,_label:&str,_f:&PreparedFile)->Observation{
    Observation::failed("unavailable","Mounted ISO diagnostics require Windows")
}
#[cfg(windows)]
fn physical_observation(recorder:&str,label:&str,f:&PreparedFile)->Observation{
    match crate::jobs::RecorderGuard::acquire(recorder){
        Ok(_guard)=>helper("disc",recorder,label,f),
        Err(e)=>Observation::failed("read_error",format!("{e:#}")),
    }
}
#[cfg(not(windows))]
fn physical_observation(_recorder:&str,_label:&str,_f:&PreparedFile)->Observation{
    Observation::failed("unavailable","Physical disc diagnostics require Windows")
}
/// Read just one file using the successful attempt's original manifest and
/// recorded image path. Caller must confirm the intended inserted disc.
/// No journal readback or reconciliation is appended by this operation.
pub fn diagnose(link:&crate::jobs::Link,attempt:i64,archive:&str,recorder:&str,confirmation:&str)->Result<Report>{
    if confirmation!="READ-SELECTED"||recorder.trim().is_empty(){bail!("Confirm intended disc and select recorder");}
    let snapshot=link.snapshot()?;
    let record=snapshot.records.iter().find(|r|r.job.id==attempt&&r.job.state=="written_unverified").context("No successful write for attempt")?;
    let manifest=record.manifest.as_ref().context("Attempt has no bound manifest")?;
    crate::image::validate_manifest(manifest)?;
    if i64::try_from(manifest.number)?!=record.job.disc_number||manifest.label!=record.job.label{bail!("Journal manifest identity mismatch");}
    let f=manifest.files.iter().find(|f|f.archive==archive).context("Select an exact archive path in the journal manifest")?;
    let source=source_observation(f);
    let image=image_observation(Path::new(&record.job.image),&manifest.label,f);
    let physical=physical_observation(recorder,&manifest.label,f);
    Ok(Report{attempt,disc:manifest.label.clone(),archive:f.archive.clone(),expected_bytes:f.bytes,expected_sha256:f.sha256.clone(),source,image,physical})
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn selected_source_reports_exact_digest_size_and_missing(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("file.bin");
        std::fs::write(&path,b"abc").unwrap();
        let mut f=PreparedFile{source:path.clone(),archive:"file.bin".into(),bytes:3,sha256:format!("{:x}",Sha256::digest(b"abc"))};
        assert_eq!(source_observation(&f).status,"matches_manifest");
        std::fs::write(&path,b"abd").unwrap();
        assert_eq!(source_observation(&f).status,"checksum_mismatch");
        f.bytes=4;assert_eq!(source_observation(&f).status,"size_mismatch");
        std::fs::remove_file(path).unwrap();assert_eq!(source_observation(&f).status,"missing");
    }
    #[test]
    fn invalid_selection_never_starts_media_diagnostic(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("jobs.sqlite.daj");
        let j=crate::jobs::Journal::create(&path).unwrap();let h="a".repeat(64);
        let m=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,reserve:0,estimated_used:2048,
            files:vec![PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:h.clone()}]};
        let id=j.begin_bound("fixture",Path::new("missing.iso"),&h,&m).unwrap();
        j.finish(id,true,"fixture").unwrap();j.record_readback(id,"fixture",false,"fixture mismatch").unwrap();
        let link=j.snapshot(&path).unwrap().link;
        assert!(diagnose(&link,id,"../file.bin","fixture","READ-SELECTED").is_err());
        assert!(diagnose(&link,id,"file.bin","fixture","").is_err());
        assert_eq!(link.snapshot().unwrap().records[0].job.verification_status.as_deref(),Some("verification_failed"));
    }
}
