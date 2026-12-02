//! Recorder discovery, explicitly authorized writing and read-only verification.
use anyhow::{bail,Result};
use serde::{Serialize,Deserialize};

#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Recorder {
    pub id:String,
    pub vendor:String,
    pub product:String,
    pub revision:String,
    pub paths:Vec<String>,
    pub profiles:Vec<i32>,
    pub media:Option<Media>,
    pub inspection_error:Option<String>,
}
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Media{
    pub physical_type:i32,
    pub supported:bool,
    pub physically_blank:bool,
    pub heuristically_blank:bool,
    pub status:i32,
    pub free_sectors:i64,
    pub total_sectors:i64,
}
impl Media{
    // IMAPI physical media enum: CD-R=2, DVD+R=6, DVD+R DL=8,
    // DVD-R=9, DVD-R DL=11, BD-R=18. Unknown/rewriteable media fail closed.
    pub fn type_name(&self)->&'static str{
        match self.physical_type{2=>"CD-R",6=>"DVD+R",8=>"DVD+R DL",9=>"DVD-R",11=>"DVD-R DL",18=>"BD-R",_=>"Other / unsupported"}
    }
    pub fn write_once(&self)->bool{matches!(self.physical_type,2|6|8|9|11|18)}
    // IMAPI status is a bitmask. A physically blank write-once disc can
    // report BLANK plus APPENDABLE (owner BD-R DL: 0x0006) and/or
    // FINAL_SESSION. These describe session capability, not permission
    // to append to used media. Reject overwrite-only, unknown and error
    // bits; require physical blank and explicit BLANK independently.
    pub fn rejection(&self)->Option<String>{
        if !self.supported{return Some("IMAPI does not support this medium".into());}
        if !self.write_once(){return Some(format!("Physical type {} ({}) is not supported write-once media",self.physical_type,self.type_name()));}
        if !self.physically_blank{return Some("Drive does not report physically blank media".into());}
        if self.status&2==0 || self.status& !0x000e !=0{return Some(format!("IMAPI status 0x{:04X}: requires blank bit and no unsafe or conflicting flags",self.status));}
        if self.free_sectors<=0||self.total_sectors<self.free_sectors{return Some(format!("Invalid sector counts: {} free / {} total",self.free_sectors,self.total_sectors));}
        if self.free_bytes().is_none(){return Some("Reported capacity overflow".into());}
        None
    }
    pub fn blank_candidate(&self)->bool{self.rejection().is_none()}
    pub fn details(&self)->String{
        format!("{} (type {}) | supported: {} | physically blank: {} | heuristically blank: {} | status 0x{:04X} | sectors {} free / {} total",self.type_name(),self.physical_type,self.supported,self.physically_blank,self.heuristically_blank,self.status,self.free_sectors,self.total_sectors)
    }
    pub fn fits_image(&self,bytes:u64)->bool{
        self.blank_candidate()&&bytes>0&&bytes%2048==0&&self.free_bytes().is_some_and(|free|bytes<=free)
    }
    pub fn free_bytes(&self)->Option<u64>{
        u64::try_from(self.free_sectors).ok()?.checked_mul(2048)
    }
}
/// Exact writable bytes for a particular inspected blank medium, before planner reserve.
pub fn planning_capacity(d:&Discovery,id:&str,reserve:u64)->Result<u64>{
    use anyhow::Context;
    d.validate()?;
    let r=d.recorders.iter().find(|r|r.id==id).context("Selected recorder not found")?;
    let m=r.media.as_ref().context("Selected recorder has no inspected medium")?;
    if let Some(reason)=m.rejection(){bail!("Media not eligible: {reason}; {}",m.details());}
    let bytes=m.free_bytes().context("Invalid reported capacity")?;
    if bytes<=reserve{bail!("Reported writable capacity does not exceed planner reserve");}
    Ok(bytes)
}
#[derive(Debug,Serialize,Deserialize)]
pub struct Discovery{
    pub recorders:Vec<Recorder>,
    pub errors:Vec<String>,
}
impl Discovery{
    pub fn validate(&self)->Result<()>{
        let mut ids=std::collections::HashSet::new();
        for r in &self.recorders{
            if r.id.trim().is_empty()||!ids.insert(&r.id){bail!("Invalid or duplicate recorder identity");}
            if r.media.is_some()&&r.inspection_error.is_some(){bail!("Conflicting recorder inspection result");}
        }
        Ok(())
    }
}
#[cfg(windows)]
pub fn discover()->Result<Discovery>{
    use anyhow::Context;
    use std::process::Command;
    let work=crate::storage::helper_temp("das-optical-")?;
    let script=work.path().join("discover.ps1");
    std::fs::write(&script,include_str!("imapi_discover.ps1"))?;
    let result=crate::storage::helper_env(&mut Command::new("powershell.exe"),work.path())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
        .arg(script).output().context("Starting IMAPI recorder discovery")?;
    if !result.status.success(){bail!("Recorder discovery failed: {}",String::from_utf8_lossy(&result.stderr));}
    let result:Discovery=serde_json::from_slice(&result.stdout).context("Invalid IMAPI discovery response")?;
    result.validate()?;Ok(result)
}
#[cfg(not(windows))]
pub fn discover()->Result<Discovery>{bail!("Optical discovery requires Windows")}

#[cfg(test)]
mod tests{
    use super::*;
    fn media(kind:i32)->Media{Media{physical_type:kind,supported:true,physically_blank:true,heuristically_blank:true,status:2,free_sectors:100,total_sectors:100}}
    #[test]fn media_policy(){
        for n in [2,6,8,9,11,18]{assert!(media(n).blank_candidate());}
        for n in [0,1,3,4,5,7,10,12,13,14,15,16,17,19,20,21,22]{assert!(!media(n).blank_candidate());}
        let mut m=media(18);m.physically_blank=false;assert!(!m.blank_candidate());
        let mut m=media(18);m.heuristically_blank=false;m.status=0x000a;
        assert!(m.blank_candidate());assert!(m.rejection().is_none());
        for status in [0x0003,0x0007,0x0406,0x0806,0x1006,0x2006,0x4006,0x8006,0x0106]{
            m.status=status;assert!(!m.blank_candidate());assert!(m.rejection().is_some());
        }
        m.status=2;m.free_sectors=23_652_352;m.total_sectors=23_652_352;
        assert_eq!(m.free_bytes(),Some(48_440_016_896));assert!(m.blank_candidate());
        let mut m=media(18);m.free_sectors=-1;assert_eq!(m.free_bytes(),None);assert!(!m.blank_candidate());
        let mut m=media(18);m.status=0x8000;assert!(!m.blank_candidate());
        let m=media(18);assert_eq!(m.free_bytes(),Some(204800));
        assert!(m.fits_image(204800));assert!(!m.fits_image(206848));assert!(!m.fits_image(1));assert!(!m.fits_image(0));
        for status in [0,1,3,4,8,16,0x400,0x800,0x1000,0x2000,0x4000,0x8000,-1]{let mut m=media(18);m.status=status;assert!(!m.fits_image(2048));}
    }
    #[test]fn native_media_policy_matches_documented_enum(){
        for (kind,name) in [(2,"CD-R"),(6,"DVD+R"),(8,"DVD+R DL"),(9,"DVD-R"),(11,"DVD-R DL"),(18,"BD-R")]{
            assert_eq!(media(kind).type_name(),name);
            assert!(media(kind).write_once());
        }
        for kind in [5,7,10,13,19]{assert!(!media(kind).write_once());}
        let script=include_str!("imapi_burn.ps1");
        assert!(script.contains("@(2,6,8,9,11,18)"));
        assert!(script.contains("$mediaStatus -band 2"));
        assert!(script.contains("$mediaStatus -band (-bnot 14)"));
        assert!(script.contains("Test-BlankWriteOnceStatus $mediaStatus"));
        assert!(script.contains("ForceMediaToBeClosed = $true"));
    }
    #[test]fn empty_discovery_and_duplicate_ids(){
        let d:Discovery=serde_json::from_str(r#"{"recorders":[],"errors":[]}"#).unwrap();d.validate().unwrap();
        let r=Recorder{id:"id".into(),vendor:String::new(),product:String::new(),revision:String::new(),paths:vec![],profiles:vec![],media:None,inspection_error:Some("No medium".into())};
        let d=Discovery{recorders:vec![r.clone(),r],errors:vec![]};assert!(d.validate().is_err());
    }
    #[cfg(windows)]
    #[test]fn native_discovery_smoke(){discover().expect("Native IMAPI discovery").validate().unwrap();}
}


/// Read-only authorization preview. This is never permission to write later:
/// the actual writer must repeat all checks under exclusive access.
#[derive(Debug,Serialize)]
pub struct BurnPreview{
    pub recorder_id:String,pub image_bytes:u64,pub image_sha256:String,
    pub media_type:String,pub free_bytes:u64,pub verified_files:usize,
}
fn eligible<'a>(d:&'a Discovery,id:&str,bytes:u64)->Result<&'a Media>{
    use anyhow::Context;
    d.validate()?;
    let r=d.recorders.iter().find(|r|r.id==id).context("Selected recorder not found")?;
    let m=r.media.as_ref().context("Selected recorder has no inspected medium")?;
    if let Some(reason)=m.rejection(){bail!("Media not eligible: {reason}; {}",m.details());}
    if !m.fits_image(bytes){bail!("Invalid image length or insufficient writable capacity; {}",m.details());}
    Ok(m)
}
pub fn burn_preview(manifest:&crate::image::PreparedDisc,image:&std::path::Path,id:&str)->Result<BurnPreview>{
    if id.trim().is_empty(){bail!("Explicit recorder identity required");}
    // Image verification mounts a virtual ISO only, never a physical recorder.
    let verified=crate::image::verify_udf(manifest,image)?;
    let discovery=discover()?;
    let m=eligible(&discovery,id,verified.image_bytes)?;
    Ok(BurnPreview{recorder_id:id.to_owned(),image_bytes:verified.image_bytes,image_sha256:verified.sha256,
        media_type:m.type_name().into(),free_bytes:m.free_bytes().unwrap_or(0),verified_files:verified.files})
}
/// GUI assignment preview: a matching managed receipt avoids mounting and
/// hashing the ISO here. The writer still performs full content/hash checks
/// under its deny-write guard, plus native preflight, before writing.
pub fn assignment_preview(manifest:&crate::image::PreparedDisc,image:&std::path::Path,id:&str,approved:&str)->Result<BurnPreview>{
    validate_authorization(id,approved,"WRITE-ONCE")?;
    match crate::image::assignment_receipt(manifest,image,approved){
        Ok(Some(receipt))=>{
            let discovery=discover()?;
            let m=eligible(&discovery,id,receipt.bytes)?;
            // Zero means no files were reverified in this preview; the GUI
            // explicitly labels this as historical metadata only.
            Ok(BurnPreview{recorder_id:id.to_owned(),image_bytes:receipt.bytes,image_sha256:receipt.sha256,
                media_type:m.type_name().into(),free_bytes:m.free_bytes().unwrap_or(0),verified_files:0})
        }
        // Legacy or unusable metadata takes the original strict preview path.
        // An approved SHA mismatch still fails, never grants write authority.
        Ok(None)|Err(_)=>{
            let p=burn_preview(manifest,image,id)?;
            if !p.image_sha256.eq_ignore_ascii_case(approved){bail!("Approved SHA-256 mismatch");}
            Ok(p)
        }
    }
}
#[cfg(test)]
mod preview_tests{
    use super::*;
    #[test]fn explicit_target_and_capacity(){
        let m=Media{physical_type:18,supported:true,physically_blank:true,heuristically_blank:true,status:2,free_sectors:100,total_sectors:100};
        let r=Recorder{id:"drive-A".into(),vendor:"test".into(),product:"test".into(),revision:String::new(),paths:vec![],profiles:vec![],media:Some(m),inspection_error:None};
        let mut d=Discovery{recorders:vec![r],errors:vec![]};
        assert!(eligible(&d,"drive-A",204800).is_ok());
        assert!(eligible(&d,"drive-B",2048).is_err());
        assert!(eligible(&d,"drive-A",206848).is_err());
        assert!(eligible(&d,"drive-A",2047).is_err());
        d.recorders[0].media.as_mut().unwrap().physically_blank=false;
        assert!(eligible(&d,"drive-A",2048).is_err());
        d.recorders[0].media=None;
        assert!(eligible(&d,"drive-A",2048).is_err());
    }
}


#[derive(Debug,Serialize)]
pub struct BurnReceipt {
    pub recorder_id:String,pub image_sha256:String,pub image_bytes:u64,
    pub status:String,
}
pub(crate) fn validate_authorization(id:&str,hash:&str,confirmation:&str)->Result<()>{
    if id.trim().is_empty(){bail!("Explicit recorder identity required");}
    if hash.len()!=64||!hash.bytes().all(|b|b.is_ascii_hexdigit()){bail!("Expected SHA-256 required");}
    if confirmation!="WRITE-ONCE"{bail!("Explicit WRITE-ONCE confirmation required");}
    Ok(())
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize)]
#[serde(rename_all="snake_case")]
pub enum BurnStage{Activity(crate::progress::Event),VerifyingImage,InspectingRecorder,CheckingMedia,WritingAndFinalizing,WritingProgress{written_sectors:u64,total_sectors:u64},ReleasingRecorder,WrittenUnverified}
fn parse_stage(line:&str)->Option<BurnStage>{
    match line.trim(){
        "DAS_STAGE CHECKING_MEDIA"=>Some(BurnStage::CheckingMedia),
        "DAS_STAGE WRITING"=>Some(BurnStage::WritingAndFinalizing),
        "DAS_STAGE RELEASING"=>Some(BurnStage::ReleasingRecorder),
        _=>None,
    }
}
// Accept only the ordered native protocol. A completion marker alone is not evidence
// that the expected writer lifecycle ran.
#[derive(Default)]
struct WriterProtocol { next: usize, invalid: bool, last_progress:Option<(u64,u64)>, last_hash_progress:Option<(u64,u64)> }
impl WriterProtocol {
    fn observe(&mut self,line:&str)->Option<BurnStage>{
        let line=line.trim();
        if line.is_empty(){return None;}
        if line.starts_with("DAS_HASH_PROGRESS "){
            if self.next!=0{self.invalid=true;return None;}
            if let Some((done,total))=crate::progress::counts(line,"DAS_HASH_PROGRESS "){
                if self.last_hash_progress.is_none_or(|(old,n)|n==total&&done>=old){
                    self.last_hash_progress=Some((done,total));
                    return Some(BurnStage::Activity(crate::progress::Event{stage:"Native approved ISO checksum",done,total:Some(total),unit:crate::progress::Unit::Bytes}));
                }
            }
            return None;
        }
        if let Some(data)=line.strip_prefix("DAS_PROGRESS "){
            if self.next!=2{self.invalid=true;return None;}
            let mut fields=data.split_ascii_whitespace();
            let sample=fields.next().and_then(|s|s.parse::<u64>().ok()).zip(fields.next().and_then(|s|s.parse::<u64>().ok()));
            if let Some((written,total))=sample{
                if fields.next().is_none()&&total>0&&written<=total{
                    if self.last_progress.is_none_or(|(last,count)|total==count&&written>=last){
                        self.last_progress=Some((written,total));
                        return Some(BurnStage::WritingProgress{written_sectors:written,total_sectors:total});
                    }
                }
            }
            // Optional numerical telemetry can be dropped without changing write outcome.
            return None;
        }
        let expected=["DAS_STAGE CHECKING_MEDIA","DAS_STAGE WRITING","DAS_STAGE RELEASING","WRITE_COMPLETED"];
        if expected.get(self.next).copied()!=Some(line){self.invalid=true;return None;}
        self.next+=1;
        parse_stage(line)
    }
    fn completed(&self)->bool{!self.invalid&&self.next==4}
}
#[cfg(windows)]
fn burn(manifest:&crate::image::PreparedDisc,image:&std::path::Path,id:&str,hash:&str,confirmation:&str,progress:&mut dyn FnMut(BurnStage))->Result<BurnReceipt>{
    use anyhow::Context;
    use std::process::Command;
    validate_authorization(id,hash,confirmation)?;
    progress(BurnStage::VerifyingImage);
    // Keep deny-write/delete handle through native checksum and write.
    let (image_bytes,guard,image)=crate::image::prepare_udf_for_native_write(manifest,image)?;
    progress(BurnStage::InspectingRecorder);
    let discovery=discover()?;
    let media=eligible(&discovery,id,image_bytes)?;
    let work=crate::storage::helper_temp("das-burn-")?;
    let script=work.path().join("burn.ps1");
    std::fs::write(&script,include_str!("imapi_burn.ps1"))?;
    use std::io::{BufRead,BufReader,Read};
    use std::process::Stdio;
    let mut child=crate::storage::helper_env(&mut Command::new("powershell.exe"),work.path())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
        .arg(script).env("DAS_BURN_IMAGE",&image).env("DAS_BURN_ID",id)
        .env("DAS_BURN_HASH",hash).env("DAS_BURN_BYTES",image_bytes.to_string())
        .env("DAS_BURN_MEDIA",media.physical_type.to_string())
        .env("DAS_BURN_CONFIRM",confirmation)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("Starting experimental writer; if interrupted, inspect media before retrying")?;
    let stderr=child.stderr.take().context("Missing writer stderr")?;
    // Drain stderr concurrently to prevent pipe deadlock during the physical write.
    let drain=std::thread::spawn(move||{let mut data=Vec::new();let mut reader=stderr;let result=reader.read_to_end(&mut data);(result,data)});
    let stdout=child.stdout.take().context("Missing writer stdout")?;
    let mut protocol=WriterProtocol::default();
    let mut read_error=None;
    for line in BufReader::new(stdout).lines(){
        match line{
            Ok(line)=>{if let Some(stage)=protocol.observe(&line){progress(stage);}}
            Err(e)=>{read_error=Some(e);break;}
        }
    }
    let status=child.wait()?;
    let (stderr_result,stderr)=drain.join().map_err(|_|anyhow::anyhow!("Writer diagnostics worker failed"))?;
    drop(guard);
    stderr_result?;
    if !status.success(){bail!("Writer failed; media may be partially written. Do not retry automatically: {}",String::from_utf8_lossy(&stderr));}
    if !protocol.completed()||read_error.is_some(){bail!("Unknown write outcome; inspect media before retrying");}
    // Native ordered success means the approved raw checksum passed.
    Ok(BurnReceipt{recorder_id:id.into(),image_sha256:hash.to_ascii_lowercase(),image_bytes,status:"written_unverified".into()})
}
#[cfg(not(windows))]
fn burn(_manifest:&crate::image::PreparedDisc,_image:&std::path::Path,id:&str,hash:&str,confirmation:&str,_progress:&mut dyn FnMut(BurnStage))->Result<BurnReceipt>{
    validate_authorization(id,hash,confirmation)?;
    bail!("Native physical writing requires Windows")
}
#[cfg(test)]
mod burn_tests{
    use super::*;
    #[test]fn writer_protocol_requires_ordered_lifecycle(){
        let valid=["DAS_STAGE CHECKING_MEDIA","DAS_STAGE WRITING","DAS_STAGE RELEASING","WRITE_COMPLETED"];
        let mut p=WriterProtocol::default();
        assert!(matches!(p.observe("DAS_HASH_PROGRESS 0 2048"),Some(BurnStage::Activity(_))));
        assert!(matches!(p.observe("DAS_HASH_PROGRESS 1024 2048"),Some(BurnStage::Activity(_))));
        assert_eq!(p.observe("DAS_HASH_PROGRESS 512 2048"),None);
        assert_eq!(p.observe("DAS_HASH_PROGRESS 1024 4096"),None);
        assert!(matches!(p.observe("DAS_HASH_PROGRESS 2048 2048"),Some(BurnStage::Activity(_))));
        for line in valid {p.observe(line);}
        assert!(p.completed());
        for lines in [
            vec!["WRITE_COMPLETED"],
            vec![valid[0],valid[2],valid[1],valid[3]],
            vec![valid[0],valid[1],valid[1],valid[2],valid[3]],
            vec![valid[0],valid[1],valid[2]],
            vec![valid[0],valid[1],valid[2],valid[3],"unexpected"],
            vec![valid[0],valid[1],valid[2],valid[3],valid[3]],
        ] {
            let mut p=WriterProtocol::default();
            for line in lines {p.observe(line);}
            assert!(!p.completed());
        }
    }
    #[test]fn detailed_progress_does_not_replace_lifecycle(){
        let mut p=WriterProtocol::default();
        p.observe("DAS_STAGE CHECKING_MEDIA");p.observe("DAS_STAGE WRITING");
        assert_eq!(p.observe("DAS_PROGRESS 25 100"),Some(BurnStage::WritingProgress{written_sectors:25,total_sectors:100}));
        for line in ["DAS_PROGRESS 24 100","DAS_PROGRESS 101 100","DAS_PROGRESS 30 200","DAS_PROGRESS bad 100","DAS_PROGRESS 0 0"]{assert_eq!(p.observe(line),None);}
        assert_eq!(p.observe("DAS_PROGRESS 100 100"),Some(BurnStage::WritingProgress{written_sectors:100,total_sectors:100}));
        assert!(!p.completed());
        p.observe("DAS_STAGE RELEASING");p.observe("WRITE_COMPLETED");assert!(p.completed());
        let mut p=WriterProtocol::default();p.observe("DAS_PROGRESS 1 2");
        for line in ["DAS_STAGE CHECKING_MEDIA","DAS_STAGE WRITING","DAS_STAGE RELEASING","WRITE_COMPLETED"]{p.observe(line);}
        assert!(!p.completed());
    }
    #[cfg(windows)]
    #[test]fn native_telemetry_and_stream_without_hardware(){
        let tmp=tempfile::tempdir().unwrap();let script=tmp.path().join("burn.ps1");
        std::fs::write(&script,include_str!("imapi_burn.ps1")).unwrap();
        let result=std::process::Command::new("powershell.exe").args(["-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"]).arg(script).arg("-TelemetrySelfTest").env("DAS_STREAM_TEST_FIXTURE",tmp.path().join("native-stream.bin")).output().unwrap();
        assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(),"TELEMETRY_SELFTEST_PASSED");
        let fixture=std::fs::read(tmp.path().join("native-stream.bin")).unwrap();
        assert_eq!(fixture,(0..4096).map(|i|(i%251) as u8).collect::<Vec<_>>());
    }
    #[test]fn explicit_authorization(){
        let hash="a".repeat(64);
        assert!(validate_authorization("drive",&hash,"WRITE-ONCE").is_ok());
        assert!(validate_authorization("",&hash,"WRITE-ONCE").is_err());
        assert!(validate_authorization("drive","bad","WRITE-ONCE").is_err());
        assert!(validate_authorization("drive",&hash,"yes").is_err());
    }
    #[cfg(windows)]
    #[test]fn writer_helper_rejects_missing_confirmation(){
        let tmp=tempfile::tempdir().unwrap();let script=tmp.path().join("burn.ps1");
        std::fs::write(&script,include_str!("imapi_burn.ps1")).unwrap();
        let result=std::process::Command::new("powershell.exe").args(["-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"]).arg(script)
            .env("DAS_BURN_CONFIRM","").output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Explicit WRITE-ONCE confirmation required"));
    }
}

pub fn burn_logged_with_progress(journal:&crate::jobs::Journal,manifest:&crate::image::PreparedDisc,image:&std::path::Path,id:&str,hash:&str,confirmation:&str,progress:&mut dyn FnMut(BurnStage))->Result<BurnReceipt>{
    validate_authorization(id,hash,confirmation)?;
    let image=image.canonicalize()?;
    let _guard=crate::jobs::RecorderGuard::acquire(id)?;
    let attempt=journal.begin_bound(id,&image,hash,manifest)?;
    match burn(manifest,&image,id,hash,confirmation,progress){
        Ok(receipt)=>{journal.finish(attempt,true,"Native writer returned successfully; physical readback pending")?;progress(BurnStage::WrittenUnverified);Ok(receipt)}
        Err(e)=>{journal.finish(attempt,false,&format!("{e:#}"))?;Err(e)}
    }
}

pub fn burn_logged(journal:&crate::jobs::Journal,manifest:&crate::image::PreparedDisc,image:&std::path::Path,id:&str,hash:&str,confirmation:&str)->Result<BurnReceipt>{
    burn_logged_with_progress(journal,manifest,image,id,hash,confirmation,&mut |_|{})
}
#[cfg(test)]
#[test]fn stage_protocol(){
    assert_eq!(parse_stage("DAS_STAGE WRITING"),Some(BurnStage::WritingAndFinalizing));
    assert_eq!(parse_stage("DAS_STAGE CHECKING_MEDIA"),Some(BurnStage::CheckingMedia));
    assert_eq!(parse_stage("DAS_STAGE RELEASING"),Some(BurnStage::ReleasingRecorder));
    assert_eq!(parse_stage("WRITE_COMPLETED"),None);
    assert_eq!(parse_stage("DAS_STAGE UNKNOWN"),None);
}


#[derive(Debug,Serialize)]
pub struct DiscReadback{
    pub recorder_id:String,pub disc_number:usize,pub label:String,pub files:usize,pub payload_bytes:u64,
    pub status:String,
}
#[cfg(windows)]
pub fn verify_disc(manifest:&crate::image::PreparedDisc,id:&str)->Result<DiscReadback>{
    readback(manifest,id,false)
}
#[cfg(windows)]
fn readback(manifest:&crate::image::PreparedDisc,id:&str,structure_only:bool)->Result<DiscReadback>{
    use anyhow::Context;
    crate::image::validate_manifest(manifest)?;
    let _guard=crate::jobs::RecorderGuard::acquire(id)?;
    let payload_bytes=manifest.files.iter().try_fold(0u64,|sum,f|sum.checked_add(f.bytes).context("Payload size overflow"))?;
    let work=crate::storage::helper_temp("das-readback-")?;
    let script=work.path().join("readback.ps1");
    let path=work.path().join("manifest.json");
    std::fs::write(&script,include_str!("imapi_readback.ps1"))?;
    std::fs::write(&path,serde_json::to_vec(manifest)?)?;
    let mut command=std::process::Command::new("powershell.exe");
    crate::storage::helper_env(&mut command,work.path())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
        .arg(script).env("DAS_READBACK_ID",id).env("DAS_READBACK_MANIFEST",path);
    if structure_only{command.arg("-StructureOnly");}
    let result=command.output().context("Starting physical readback verifier")?;
    if !result.status.success(){bail!("Physical readback failed: {}",String::from_utf8_lossy(&result.stderr));}
    let status=readback_assurance(structure_only,String::from_utf8_lossy(&result.stdout).trim())?;
    Ok(DiscReadback{recorder_id:id.into(),disc_number:manifest.number,label:manifest.label.clone(),files:manifest.files.len(),payload_bytes,status:status.into()})
}
#[cfg(not(windows))]
pub fn verify_disc(_manifest:&crate::image::PreparedDisc,_id:&str)->Result<DiscReadback>{bail!("Physical readback requires Windows")}
#[cfg(any(windows,test))]
fn readback_assurance(structure_only:bool,output:&str)->Result<&'static str>{
    match (structure_only,output){
        (true,"STRUCTURE_CHECK_COMPLETED")=>Ok("structure_checked_not_content_verified"),
        (false,"READBACK_COMPLETED")=>Ok("content_verified"),
        _=>bail!("Unknown or mismatched readback outcome"),
    }
}
/// Quick names/sizes check; never changes the full-readback journal state.
pub fn check_logged_structure(journal:&crate::jobs::Journal,attempt:i64,recorder:&str)->Result<DiscReadback>{
    let manifest=journal.verification_manifest(attempt)?;
    #[cfg(windows)]
    {
        match readback(&manifest,recorder,true){
            Ok(receipt)=>{journal.record_structure_check(attempt,recorder,true,&serde_json::to_string(&receipt)?)?;Ok(receipt)}
            Err(e)=>{journal.record_structure_check(attempt,recorder,false,&format!("{e:#}"))?;Err(e)}
        }
    }
    #[cfg(not(windows))]
    {let _=(manifest,recorder);bail!("Physical structure check requires Windows")}
}
#[cfg(test)]
mod readback_tests{
    use super::*;
    #[test]fn quick_and_full_assurance_cannot_be_interchanged(){
        assert_eq!(readback_assurance(true,"STRUCTURE_CHECK_COMPLETED").unwrap(),"structure_checked_not_content_verified");
        assert_eq!(readback_assurance(false,"READBACK_COMPLETED").unwrap(),"content_verified");
        assert!(readback_assurance(false,"STRUCTURE_CHECK_COMPLETED").is_err());
        assert!(readback_assurance(true,"READBACK_COMPLETED").is_err());
        let t=tempfile::tempdir().unwrap();let path=t.path().join("jobs.sqlite.daj");
        let j=crate::jobs::Journal::create(&path).unwrap();let h="a".repeat(64);
        let m=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,reserve:0,estimated_used:2048,
            files:vec![crate::image::PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:h.clone()}]};
        let id=j.begin_bound("fixture",std::path::Path::new("missing.iso"),&h,&m).unwrap();
        j.finish(id,true,"fixture").unwrap();j.record_readback(id,"fixture",false,"prior failed full check").unwrap();
        assert!(check_logged_structure(&j,id+1,"fixture").is_err());
        assert_eq!(j.snapshot(&path).unwrap().records[0].job.verification_status.as_deref(),Some("verification_failed"));
    }
    #[test]fn malformed_manifest_rejected(){
        let p=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,estimated_used:0,reserve:0,files:vec![]};
        assert!(verify_disc(&p,"").is_err());
    }
}

pub fn verify_logged_disc(journal:&crate::jobs::Journal,attempt:i64,recorder:&str)->Result<DiscReadback>{
    let manifest=journal.verification_manifest(attempt)?;
    match verify_disc(&manifest,recorder){
        Ok(receipt)=>{journal.record_readback(attempt,recorder,true,&serde_json::to_string(&receipt)?)?;Ok(receipt)}
        Err(e)=>{journal.record_readback(attempt,recorder,false,&format!("{e:#}"))?;Err(e)}
    }
}

#[cfg(test)]
#[test]
fn detected_planning_capacity_uses_free_sectors(){
    let media=Media{physical_type:9,supported:true,physically_blank:true,heuristically_blank:true,status:2,free_sectors:2_000_000,total_sectors:2_200_000};
    let mut d=Discovery{recorders:vec![Recorder{id:"dvd".into(),vendor:"fixture".into(),product:"fixture".into(),revision:"".into(),paths:vec![],profiles:vec![],media:Some(media),inspection_error:None}],errors:vec![]};
    assert_eq!(planning_capacity(&d,"dvd",50_000_000).unwrap(),4_096_000_000);
    assert!(planning_capacity(&d,"wrong",0).is_err());
    assert!(planning_capacity(&d,"dvd",4_096_000_000).is_err());
    d.recorders[0].media.as_mut().unwrap().status=0;
    assert!(planning_capacity(&d,"dvd",0).is_err());
    let m=d.recorders[0].media.as_mut().unwrap();m.status=2;m.physical_type=5;
    assert!(planning_capacity(&d,"dvd",0).is_err());
}

#[cfg(test)]
#[test]fn owner_bdr_dl_blank_appendable_regression(){
    let m=Media{physical_type:18,supported:true,physically_blank:true,heuristically_blank:true,status:0x0006,free_sectors:23_652_352,total_sectors:23_652_352};
    let d=Discovery{recorders:vec![Recorder{id:"fixture".into(),vendor:"".into(),product:"BDR-UD02".into(),revision:"".into(),paths:vec![],profiles:vec![],media:Some(m.clone()),inspection_error:None}],errors:vec![]};
    assert_eq!(planning_capacity(&d,"fixture",50_000_000).unwrap(),48_440_016_896);
    assert!(eligible(&d,"fixture",48_440_016_896).is_ok());
    assert!(eligible(&d,"fixture",48_440_018_944).is_err());
    let mut m=m;
    for status in 0..=0xffff{
        m.status=status;
        assert_eq!(m.blank_candidate(),matches!(status,2|6|10|14),"status {status:#06x}");
    }
    m.status=6;m.physically_blank=false;assert!(!m.blank_candidate());
    m.physically_blank=true;m.supported=false;assert!(!m.blank_candidate());
    m.supported=true;m.physical_type=19;assert!(!m.blank_candidate());
    m.physical_type=18;m.free_sectors=0;assert!(!m.blank_candidate());
    m.free_sectors=m.total_sectors+1;assert!(!m.blank_candidate());
}
