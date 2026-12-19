//! Read-only preflight for optical image generation. No media is written.
use super::*;
use serde::Serialize;

#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct PreparedFile {
    pub source:PathBuf,
    pub archive:String,
    pub bytes:u64,
    pub sha256:String,
}
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct PreparedDisc {
    pub number:usize,
    pub label:String,
    pub capacity:u64,
    pub estimated_used:u64,
    pub reserve:u64,
    pub files:Vec<PreparedFile>,
}
fn safe_component(s:&str)->bool {
    if s.is_empty()||s=="."||s==".."||s.ends_with('.')||s.ends_with(' ')||s.encode_utf16().count()>127{return false;}
    if s.chars().any(|c|c.is_control()||"<>:\"\\|?*".contains(c)){return false;}
    let stem=s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if ["CON","PRN","AUX","NUL","CONIN$","CONOUT$"].contains(&stem.as_str()){return false;}
    if let Some(n)=stem.strip_prefix("COM").or_else(||stem.strip_prefix("LPT")){
        if ["1","2","3","4","5","6","7","8","9","¹","²","³"].contains(&n){return false;}
    }
    true
}
fn check_paths(files:&[Entry])->Result<()>{
    let mut leaf=HashSet::new();let mut dirs:HashMap<String,String>=HashMap::new();
    for f in files{
        if f.archive.split('/').any(|s|!safe_component(s)){bail!("Unsupported optical archive path: {}",f.archive);}
        let key=f.archive.to_lowercase();
        if !leaf.insert(key){bail!("Duplicate optical archive path: {}",f.archive);}
        for (i,_) in f.archive.match_indices('/'){
            let path=&f.archive[..i];let key=path.to_lowercase();
            if let Some(prior)=dirs.insert(key,path.to_owned()){
                if prior!=path{bail!("Conflicting directory spelling: {prior} and {path}");}
            }
        }
    }
    if let Some(key)=leaf.iter().find(|s|dirs.contains_key(*s)){bail!("File/directory collision: {key}");}
    Ok(())
}
// This snapshot checks bytes and hashes at preflight time, not during a subsequent image write.
/// Validate a prepared manifest against the saved plan without accessing sources.
pub fn matches_planned_disc(d:&Disc,reserve:u64,m:&PreparedDisc)->bool{
    if d.number!=m.number||d.label!=m.label||d.capacity!=m.capacity||reserve!=m.reserve||d.estimated_used!=m.estimated_used||d.files.len()!=m.files.len(){return false;}
    let expected:std::collections::HashMap<_,_>=d.files.iter().map(|f|(&f.archive,f)).collect();
    expected.len()==m.files.len() && m.files.iter().all(|f|expected.get(&f.archive).is_some_and(|e|e.source==f.source&&e.bytes==f.bytes&&e.sha256.as_ref().is_none_or(|h|h.eq_ignore_ascii_case(&f.sha256))))
}
pub fn check_planned_manifest(p:&Plan,m:&PreparedDisc)->Result<()>{
    validate_manifest(m)?;
    if !p.discs.iter().any(|d|matches_planned_disc(d,p.reserve,m)){bail!("Preparation manifest does not match the saved project disc");}
    Ok(())
}
pub fn prepare(p:&Plan,number:usize)->Result<PreparedDisc>{
    progress::checkpoint()?;
    editing::validate(p)?;
    let d=p.discs.iter().find(|d|d.number==number).context("Disc not found")?;
    if d.files.is_empty(){bail!("Cannot prepare an empty disc");}
    check_paths(&d.files)?;
    let mut files=Vec::with_capacity(d.files.len());
    let total=d.files.iter().try_fold(0u64,|sum,f|sum.checked_add(f.bytes).context("Payload size overflow"))?;
    let mut hashed=0u64;
    progress::report("Hashing source files",0,Some(total),progress::Unit::Bytes);
    for f in &d.files {
        let before=progress::io_boundary(||std::fs::symlink_metadata(&f.source))?.with_context(||format!("Source unavailable: {}",f.source.display()))?;
        if redirected(&before)||!before.is_file()||before.len()!=f.bytes{bail!("Source type or size changed: {}",f.archive);}
        let before_time=before.modified()?;
        let sha256=digest_counted(&f.source,|n|{hashed=hashed.saturating_add(n);progress::report("Hashing source files",hashed,Some(total),progress::Unit::Bytes);}).with_context(||format!("Hashing {}",f.archive))?;
        let after=progress::io_boundary(||std::fs::symlink_metadata(&f.source))??;
        if redirected(&after)||!after.is_file()||after.len()!=f.bytes||after.modified()?!=before_time{bail!("Source changed during hashing: {}",f.archive);}
        if let Some(expected)=&f.sha256{if !expected.eq_ignore_ascii_case(&sha256){bail!("Source checksum changed: {}",f.archive);}}
        files.push(PreparedFile{source:f.source.clone(),archive:f.archive.clone(),bytes:f.bytes,sha256});
    }
    progress::checkpoint()?;
    Ok(PreparedDisc{number:d.number,label:d.label.clone(),capacity:d.capacity,estimated_used:d.estimated_used,reserve:p.reserve,files})
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn image_preflight_honors_cancellation_and_preserves_source_errors(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let src=t.path().join("fixture.bin");
        let entry=Entry{source:src.clone(),archive:"fixture.bin".into(),bytes:4,sha256:None};
        let p=plan(&[entry],50000,0,Strategy::Sequential).unwrap();
        let flag=Arc::new(AtomicBool::new(true));
        let error=progress::cancellable(flag.clone(),||prepare(&p,1)).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"));
        flag.store(false,Ordering::Relaxed);
        let error=progress::cancellable(flag.clone(),||prepare(&p,1)).unwrap_err();
        assert!(format!("{error:#}").contains("Source unavailable"));
        std::fs::write(&src,b"data").unwrap();
        let cancel=flag.clone();
        let cancelled=progress::cancellable(flag.clone(),||progress::scoped(move|event|{
            if event.stage=="Hashing source files"&&event.done==4{cancel.store(true,Ordering::Relaxed);}
        },||prepare(&p,1)));
        assert!(format!("{:#}",cancelled.unwrap_err()).contains("cancelled"));
        flag.store(false,Ordering::Relaxed);
        let prepared=progress::cancellable(flag,||prepare(&p,1)).unwrap();
        assert_eq!(prepared.files[0].sha256,digest(&src).unwrap());
        assert_eq!(std::fs::read(&src).unwrap(),b"data");
    }
    #[test]fn preflight_hashes_and_detects_changes(){
        let tmp=tempfile::tempdir().unwrap();let src=tmp.path().join("movie.mkv");
        std::fs::write(&src,b"abcd").unwrap();
        let f=Entry{source:src.clone(),archive:"Movies/movie.mkv".into(),bytes:4,sha256:Some(digest(&src).unwrap())};
        let p=plan(&[f],50000,0,Strategy::Sequential).unwrap();
        let prepared=prepare(&p,1).unwrap();assert_eq!(prepared.files[0].sha256,digest(&src).unwrap());
        std::fs::write(&src,b"wxyz").unwrap();assert!(prepare(&p,1).is_err());
        std::fs::remove_file(&src).unwrap();assert!(prepare(&p,1).is_err());
    }
    #[test]fn reject_unsafe_optical_paths(){
        let f=|name:&str|Entry{source:"unused".into(),archive:name.into(),bytes:0,sha256:None};
        for name in ["Media/CON.txt","Media/bad?.txt","Media/trailing.","Media/bad:stream"]{assert!(check_paths(&[f(name)]).is_err());}
        assert!(check_paths(&[f("Media/A"),f("Media/a/B")]).is_err());
        assert!(check_paths(&[f("Media/A/one"),f("Media/a/two")]).is_err());
        assert!(check_paths(&[f("Media/音楽.flac")]).is_ok());
    }
}


#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct ImageReceipt {
    pub number:usize,pub label:String,pub bytes:u64,pub sha256:String,pub filesystem:String,
    pub output:PathBuf,
    pub verified_files:usize,
}

// A managed manifest is also readable by the existing PreparedDisc reader.
// The extra receipt is historical creation evidence, not authority to skip
// image verification or to write a physical disc.
#[derive(Debug,Serialize,Deserialize)]
struct ManagedImageRecord{
    managed_image_version:u32,
    #[serde(flatten)]
    manifest:PreparedDisc,
    image_receipt:ImageReceipt,
}
fn managed_manifest_path(image:&Path)->Result<PathBuf>{
    if !image.extension().is_some_and(|e|e.eq_ignore_ascii_case("iso")){
        bail!("Managed image filename must end in .iso");
    }
    crate::file_kind::Kind::Manifest.normalize(image)
}
impl ManagedImageRecord{
    fn validate(&self)->Result<()>{
        validate_manifest(&self.manifest)?;
        let r=&self.image_receipt;
        if self.managed_image_version!=1||r.number!=self.manifest.number||r.label!=self.manifest.label
            ||r.verified_files!=self.manifest.files.len()||r.filesystem!="UDF 2.01"
            ||r.bytes==0||r.bytes%2048!=0||r.bytes>self.manifest.capacity-self.manifest.reserve
            ||r.sha256.len()!=64||!r.sha256.bytes().all(|b|b.is_ascii_hexdigit()){
            bail!("Invalid managed image receipt");
        }
        Ok(())
    }
}
/// Discover the automatically saved manifest and expected SHA-256 without
/// reading the image payload. Existing full burn preflight still validates it.
// Read-only sidecar parsing; the native boundary arms only while the
// parser is reading this file. Cancellation takes precedence over parse errors.
fn read_managed_record(input:File)->Result<ManagedImageRecord>{
    let record=progress::native_read_boundary(||serde_json::from_reader(std::io::BufReader::new(input)))??;
    Ok(record)
}
pub fn load_managed_image(image:&Path)->Result<Option<(ImageReceipt,PathBuf)>>{
    Ok(load_managed_snapshot(image)?.map(|(record,path)|(record.image_receipt,path)))
}
/// One validated sidecar observation for callers requiring both receipt and manifest.
pub(crate) fn load_managed_evidence(image:&Path)->Result<Option<(ImageReceipt,PreparedDisc)>>{
    Ok(load_managed_snapshot(image)?.map(|(record,_)|(record.image_receipt,record.manifest)))
}
fn load_managed_snapshot(image:&Path)->Result<Option<(ManagedImageRecord,PathBuf)>>{
    let image=progress::io_boundary(||image.canonicalize())??;
    let path=managed_manifest_path(&image)?;
    let input=match progress::io_boundary(||File::open(&path))?{
        Ok(f)=>f,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        Err(e)=>return Err(e.into()),
    };
    let record=read_managed_record(input)?;
    record.validate()?;
    let meta=progress::io_boundary(||std::fs::metadata(&image))??;
    if !meta.is_file()||meta.len()!=record.image_receipt.bytes
        ||record.image_receipt.output!=image{
        bail!("Managed receipt does not match this image path and size");
    }
    progress::checkpoint()?;
    Ok(Some((record,path)))
}

/// A matching sidecar can provide a cheap assignment preview, but it is
/// historical metadata, not proof of current image content. A mismatched
/// or missing sidecar cannot qualify for the metadata-only preview.
pub(crate) fn assignment_receipt(manifest:&PreparedDisc,image:&Path,approved:&str)->Result<Option<ImageReceipt>>{
    validate_manifest(manifest)?;
    let Some((receipt,saved_manifest))=load_managed_evidence(image)? else{return Ok(None);};
    if serde_json::to_value(&saved_manifest)?!=serde_json::to_value(manifest)?
        ||!receipt.sha256.eq_ignore_ascii_case(approved){
        bail!("Managed image metadata differs from the selected manifest or approved checksum");
    }
    Ok(Some(receipt))
}

// Reject Windows device names, alternate data streams and ambiguous trailing characters
// before creating staging files or publishing an image.
fn checked_output_path(parent:&Path,output:&Path)->Result<PathBuf>{
    let filename=output.file_name().and_then(|n|n.to_str()).context("Invalid image filename")?;
    if !safe_component(filename){bail!("Unsafe image output filename");}
    let path=parent.join(filename);
    match progress::io_boundary(||std::fs::symlink_metadata(&path))?{
        Ok(_)=>bail!("Image output already exists"),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(path),
        Err(e)=>Err(e).context("Inspecting image output path"),
    }
}

#[cfg(test)]
#[test]
fn project_image_destination_and_recovery_are_non_destructive(){
    let t=tempfile::tempdir().unwrap();
    let project=t.path().join("archive.json.das");
    let mut p=crate::project::Project::default();
    let f=Entry{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:None};
    p.plan=Some(plan_mixed(&[f],&p.capacities,p.reserve,p.strategy).unwrap());
    let token=crate::project::save_new_revision(&project,&p).unwrap();
    let dir=project_image_directory(&project,&p.storage).unwrap();
    let path=project_image_path(&project,&p,1).unwrap();
    assert_eq!(path.parent(),Some(dir.as_path()));
    assert_eq!(project_image_path(&project,&p,1).unwrap(),path);
    let second=t.path().join("second.json.das");
    crate::project::save(&second,&p).unwrap();
    assert_ne!(project_image_directory(&second,&p.storage).unwrap(),dir);
    std::fs::write(&path,vec![0u8;2048]).unwrap();
    assert!(prepare_project_image(&project,&token,1).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),vec![0u8;2048]);
    let d=&p.plan.as_ref().unwrap().discs[0];
    let m=PreparedDisc{number:d.number,label:d.label.clone(),capacity:d.capacity,estimated_used:d.estimated_used,reserve:p.reserve,
        files:vec![PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:"a".repeat(64)}]};
    let record=ManagedImageRecord{managed_image_version:1,manifest:m,image_receipt:ImageReceipt{number:d.number,label:d.label.clone(),bytes:2048,sha256:"b".repeat(64),filesystem:"UDF 2.01".into(),output:path.canonicalize().unwrap(),verified_files:1}};
    let sidecar=managed_manifest_path(&path).unwrap();
    std::fs::write(&sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
    let (receipt,_,recovered)=prepare_project_image(&project,&token,1).unwrap();
    assert!(recovered);assert_eq!(receipt.sha256,"b".repeat(64));
    assert!(prepare_project_image(&project,"stale",1).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),vec![0u8;2048]);
    let mut changed=p.clone();changed.plan.as_mut().unwrap().discs[0].files[0].sha256=Some("c".repeat(64));
    // The saved-plan guard now rejects a mismatched assignment before it
    // can invalidate a recoverable image. Also retain the manifest-level check.
    assert!(check_planned_manifest(changed.plan.as_ref().unwrap(),&record.manifest).is_err());
    let before=std::fs::read(&project).unwrap();
    let manifest_before=std::fs::read(&sidecar).unwrap();
    let error=crate::project::save_revision(&project,&token,&changed).unwrap_err();
    assert!(error.to_string().contains("Existing image or manifest protects disc"));
    assert_eq!(std::fs::read(&project).unwrap(),before);
    assert_eq!(std::fs::read(&sidecar).unwrap(),manifest_before);
    assert!(prepare_project_image(&project,&token,1).unwrap().2);
    assert_eq!(std::fs::read(&path).unwrap(),vec![0u8;2048]);
}
#[cfg(test)]
#[test]
fn project_destination_resolution_honors_cancellation(){
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    let t=tempfile::tempdir().unwrap();
    let project=t.path().join("missing.das");
    let settings=crate::storage::Settings::default();
    let flag=Arc::new(AtomicBool::new(true));
    let err=progress::cancellable(flag.clone(),||project_image_directory(&project,&settings)).unwrap_err();
    assert!(format!("{err:#}").contains("cancelled"));
    flag.store(false,Ordering::Relaxed);
    assert!(progress::cancellable(flag.clone(),||project_image_directory(&project,&settings)).is_err());
    std::fs::write(&project,b"fixture").unwrap();
    let dir=project_image_directory(&project,&settings).unwrap();
    assert!(!dir.exists());
    let mut p=crate::project::Project::default();
    let entry=Entry{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:None};
    p.plan=Some(plan_mixed(&[entry],&p.capacities,p.reserve,p.strategy).unwrap());
    flag.store(true,Ordering::Relaxed);
    let err=progress::cancellable(flag.clone(),||project_image_path(&project,&p,1)).unwrap_err();
    assert!(format!("{err:#}").contains("cancelled"));
    assert!(!dir.exists());
    flag.store(false,Ordering::Relaxed);
    let path=progress::cancellable(flag,||project_image_path(&project,&p,1)).unwrap();
    assert_eq!(path.parent(),Some(dir.as_path()));
    assert_eq!(std::fs::read(&project).unwrap(),b"fixture");
}
#[cfg(test)]
#[test]
fn project_image_preflight_cancel_does_not_create_destination(){
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    let t=tempfile::tempdir().unwrap();
    let project=t.path().join("cancel.json.das");
    let mut p=crate::project::Project::default();
    let entry=Entry{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:None};
    p.plan=Some(plan_mixed(&[entry],&p.capacities,p.reserve,p.strategy).unwrap());
    let token=crate::project::save_new_revision(&project,&p).unwrap();
    let dir=project_image_directory(&project,&p.storage).unwrap();
    assert!(!dir.exists());
    let before=std::fs::read(&project).unwrap();
    let flag=Arc::new(AtomicBool::new(true));
    let error=progress::cancellable(flag.clone(),||prepare_project_image(&project,&token,1)).unwrap_err();
    assert!(format!("{error:#}").contains("cancelled"));
    assert!(!dir.exists());
    assert_eq!(std::fs::read(&project).unwrap(),before);
    flag.store(false,Ordering::Relaxed);
    let error=progress::cancellable(flag,||prepare_project_image(&project,"stale",1)).unwrap_err();
    assert!(format!("{error:#}").contains("Saved project changed"));
    assert!(!dir.exists());
    assert_eq!(std::fs::read(&project).unwrap(),before);
}
#[cfg(test)]
#[test]
fn managed_recovery_rejects_valid_metadata_for_different_assignment(){
    let t=tempfile::tempdir().unwrap();
    let project=t.path().join("recovery.json.das");
    let mut p=crate::project::Project::default();
    let entry=Entry{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:None};
    p.plan=Some(plan_mixed(&[entry],&p.capacities,p.reserve,p.strategy).unwrap());
    let token=crate::project::save_new_revision(&project,&p).unwrap();
    let path=project_image_path(&project,&p,1).unwrap();
    std::fs::write(&path,vec![0u8;2048]).unwrap();
    let d=&p.plan.as_ref().unwrap().discs[0];
    let mut record=ManagedImageRecord{managed_image_version:1,
        manifest:PreparedDisc{number:d.number,label:d.label.clone(),capacity:d.capacity,estimated_used:d.estimated_used,reserve:p.reserve,
            files:vec![PreparedFile{source:"offline".into(),archive:"other.bin".into(),bytes:1,sha256:"a".repeat(64)}]},
        image_receipt:ImageReceipt{number:d.number,label:d.label.clone(),bytes:2048,sha256:"b".repeat(64),filesystem:"UDF 2.01".into(),output:path.canonicalize().unwrap(),verified_files:1}};
    let sidecar=managed_manifest_path(&path).unwrap();
    std::fs::write(&sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(load_managed_evidence(&path).unwrap().is_some());
    let before=std::fs::read(&sidecar).unwrap();
    let project_before=std::fs::read(&project).unwrap();
    assert!(prepare_project_image(&project,&token,1).is_err());
    assert_eq!(std::fs::read(&sidecar).unwrap(),before);
    assert_eq!(std::fs::read(&project).unwrap(),project_before);
    record.manifest.files[0].archive="file.bin".into();
    std::fs::write(&sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
    let (receipt,manifest,recovered)=prepare_project_image(&project,&token,1).unwrap();
    assert!(recovered);
    assert_eq!(receipt.number,1);
    assert_eq!(manifest.canonicalize().unwrap(),sidecar.canonicalize().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(),vec![0u8;2048]);
    assert_eq!(std::fs::read(&project).unwrap(),project_before);
}
#[cfg(test)]
#[test]
fn managed_evidence_binds_receipt_and_manifest_in_one_validated_snapshot(){
    let t=tempfile::tempdir().unwrap();
    let image=t.path().join("fixture.iso");
    std::fs::write(&image,vec![0u8;2048]).unwrap();
    let image=image.canonicalize().unwrap();
    let sidecar=managed_manifest_path(&image).unwrap();
    assert!(load_managed_evidence(&image).unwrap().is_none());
    let mut record=ManagedImageRecord{managed_image_version:1,
        manifest:PreparedDisc{number:1,label:"DISC_001".into(),capacity:50_000_000_000,reserve:50_000_000,estimated_used:100_000_000,
            files:vec![PreparedFile{source:"offline.bin".into(),archive:"fixture.bin".into(),bytes:1,sha256:"a".repeat(64)}]},
        image_receipt:ImageReceipt{number:1,label:"DISC_001".into(),bytes:2048,sha256:"b".repeat(64),filesystem:"UDF 2.01".into(),output:image.clone(),verified_files:1}};
    std::fs::write(&sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
    let (receipt,manifest)=load_managed_evidence(&image).unwrap().unwrap();
    assert_eq!(receipt.number,manifest.number);
    assert_eq!(receipt.label,manifest.label);
    assert_eq!(manifest.files[0].archive,"fixture.bin");
    assert!(assignment_receipt(&manifest,&image,&receipt.sha256).unwrap().is_some());
    assert!(assignment_receipt(&manifest,&image,&"c".repeat(64)).is_err());
    record.manifest.label="DISC_002".into();
    std::fs::write(&sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(load_managed_evidence(&image).is_err());
    assert!(assignment_receipt(&manifest,&image,&receipt.sha256).is_err());
    assert_eq!(std::fs::read(&image).unwrap(),vec![0u8;2048]);
}
#[cfg(test)]
#[test]
fn managed_image_metadata_read_preserves_cancellation_and_missing_sidecar(){
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    let t=tempfile::tempdir().unwrap();
    let image=t.path().join("fixture.iso");
    let missing=t.path().join("missing.iso");
    std::fs::write(&image,vec![0u8;2048]).unwrap();
    let flag=Arc::new(AtomicBool::new(true));
    progress::cancellable(flag.clone(),||{
        assert!(load_managed_image(&missing).unwrap_err().to_string().contains("cancelled"));
        assert!(load_managed_image(&image).unwrap_err().to_string().contains("cancelled"));
    });
    flag.store(false,Ordering::Relaxed);
    progress::cancellable(flag.clone(),||{
        assert!(load_managed_image(&missing).is_err());
        assert!(load_managed_image(&image).unwrap().is_none());
        let sidecar=managed_manifest_path(&image.canonicalize().unwrap()).unwrap();
        std::fs::write(&sidecar,b"invalid JSON").unwrap();
        assert!(load_managed_image(&image).is_err());
        let input=File::open(&sidecar).unwrap();
        flag.store(true,Ordering::Relaxed);
        assert!(read_managed_record(input).unwrap_err().to_string().contains("cancelled"));
        assert_eq!(std::fs::read(&sidecar).unwrap(),b"invalid JSON");
    });
    assert_eq!(std::fs::read(&image).unwrap(),vec![0u8;2048]);
}
#[cfg(test)]
#[test]
fn output_path_rejects_unsafe_names_and_existing_entries(){
    let tmp=tempfile::tempdir().unwrap();
    let parent=tmp.path();
    for name in ["CON.iso","NUL.iso","bad:stream","trailing.","trailing "]{
        assert!(checked_output_path(parent,Path::new(name)).is_err(),"{name}");
    }
    assert_eq!(checked_output_path(parent,Path::new("safe.iso")).unwrap(),parent.join("safe.iso"));
    std::fs::write(parent.join("safe.iso"),b"original").unwrap();
    assert!(checked_output_path(parent,Path::new("safe.iso")).is_err());
    assert_eq!(std::fs::read(parent.join("safe.iso")).unwrap(),b"original");
    std::fs::create_dir(parent.join("directory.iso")).unwrap();
    assert!(checked_output_path(parent,Path::new("directory.iso")).is_err());
}

/// Stable per-project folder, including when several projects use the same
/// configured output root. Moving/Save As changes the folder for NEW images;
/// existing saved references remain intact. No media or source is read.
pub fn project_image_directory(project:&Path,settings:&crate::storage::Settings)->Result<PathBuf>{
    settings.validate()?;
    let project=progress::io_boundary(||project.canonicalize())??;
    let key=project.to_str().context("Non-Unicode project filename")?;
    #[cfg(windows)]
    let key=key.to_lowercase();
    let digest=format!("{:x}",Sha256::digest(key.as_bytes()));
    let root=crate::storage::directory(settings.image_output.as_deref().unwrap_or(project.parent().context("Project has no parent directory")?))?;
    Ok(root.join(format!("das-images-{}",&digest[..24])))
}
fn project_image_path(project:&Path,p:&crate::project::Project,number:usize)->Result<PathBuf>{
    let plan=p.plan.as_ref().context("Saved project has no plan")?;
    let d=plan.discs.iter().find(|d|d.number==number).context("Planned disc not found")?;
    let name=format!("{}.iso",d.label);
    if d.files.is_empty()||!safe_component(&name)||name.contains('/'){bail!("Empty disc or unsafe image filename");}
    let dir=project_image_directory(project,&p.storage)?;
    progress::checkpoint()?;
    match std::fs::create_dir(&dir){
        Ok(())=>{},
        Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},
        Err(e)=>return Err(e.into()),
    }
    let meta=progress::io_boundary(||std::fs::symlink_metadata(&dir))??;
    if !meta.is_dir()||crate::redirected(&meta){bail!("Project image directory is not a regular directory");}
    Ok(dir.join(name))
}
/// Create at a deterministic project destination, or recover an existing
/// matching receipt after a crash before autosave. Recovery does not hash
/// the ISO or imply present content integrity. Never replace either file.
pub fn prepare_project_image(project:&Path,expected_revision:&str,number:usize)->Result<(ImageReceipt,PathBuf,bool)>{
    progress::checkpoint()?;
    let (p,revision)=crate::project::load_revision(project)?;
    if revision!=expected_revision{bail!("Saved project changed; reopen before preparing images");}
    let plan=p.plan.as_ref().context("Saved project has no plan")?;
    let d=plan.discs.iter().find(|d|d.number==number).context("Planned disc not found")?;
    if let Some(link)=&p.recording_history{
        let history=link.snapshot()?;
        if !crate::jobs::planned_status(d,plan.reserve,&history.records,false).pending(){
            bail!("Disc has recording history or conflicts; inspect the journal");
        }
    }
    progress::checkpoint()?;
    let path=project_image_path(project,&p,number)?;
    match progress::io_boundary(||std::fs::symlink_metadata(&path))?{
        Ok(meta)=>{
            if !meta.is_file()||crate::redirected(&meta){bail!("Existing image is not a regular file");}
            let sidecar=managed_manifest_path(&path)?;
            let meta=progress::io_boundary(||std::fs::symlink_metadata(&sidecar))?.context("Existing ISO has no recoverable metadata; retain it and use manual image verification")?;
            if !meta.is_file()||crate::redirected(&meta){bail!("Existing image manifest is not a regular file");}
            // Recover receipt and assignment from the same validated record.
            // Reopening the sidecar could mix different observations.
            let (record,manifest)=load_managed_snapshot(&path)?.context("Existing ISO has no managed receipt")?;
            check_planned_manifest(plan,&record.manifest)?;
            if record.image_receipt.number!=number{
                bail!("Existing ISO metadata does not match this planned disc; original files retained");
            }
            progress::checkpoint()?;
            Ok((record.image_receipt,manifest,true))
        }
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
            progress::checkpoint()?;
            let (receipt,manifest)=create_udf_managed(plan,number,&path)?;
            Ok((receipt,manifest,false))
        }
        Err(e)=>Err(e.into()),
    }
}

#[cfg(windows)]
pub fn create_udf(p:&Plan,number:usize,output:&Path)->Result<ImageReceipt>{
    Ok(create_udf_inner(p,number,output,false)?.0)
}
/// GUI image creation persists the exact manifest already verified by this
/// operation and the associated receipt. No second source preparation pass.
#[cfg(windows)]
pub fn create_udf_managed(p:&Plan,number:usize,output:&Path)->Result<(ImageReceipt,PathBuf)>{
    let (receipt,path)=create_udf_inner(p,number,output,true)?;
    Ok((receipt,path.context("Managed manifest not published")?))
}
#[cfg(not(windows))]
pub fn create_udf_managed(_p:&Plan,_number:usize,_output:&Path)->Result<(ImageReceipt,PathBuf)>{
    bail!("Native IMAPI image creation requires Windows");
}
#[cfg(windows)]
fn generated_image_size(image:&Path)->Result<u64>{
    Ok(progress::io_boundary(||std::fs::metadata(image))??.len())
}
#[cfg(windows)]
fn create_udf_inner(p:&Plan,number:usize,output:&Path,managed:bool)->Result<(ImageReceipt,Option<PathBuf>)>{
    use std::io::Write;
    use std::process::Command;
    progress::checkpoint()?;
    let parent=output.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent=progress::io_boundary(||parent.canonicalize())??;
    let final_path=checked_output_path(&parent,output)?;
    let managed_path=if managed{
        Some(checked_output_path(&parent,&managed_manifest_path(&final_path)?)?)
    }else{None};
    let prepared=prepare(p,number)?;
    let usable=prepared.capacity.checked_sub(prepared.reserve).context("Invalid reserve")?;
    let payload=prepared.files.iter().try_fold(0u64,|sum,f|sum.checked_add(f.bytes).context("Payload size overflow"))?;
    let scratch=crate::storage::scratch_root(&parent)?;
    crate::storage::check_image_space(&scratch,&parent,payload,usable)?;
    progress::checkpoint()?;
    let work=tempfile::Builder::new().prefix("das-stage-").tempdir_in(&scratch)?;
    let output_work=tempfile::Builder::new().prefix("das-image-").tempdir_in(&parent)?;
    let stash=work.path().join("stash");
    std::fs::create_dir(&stash)?;
    let stage=work.path().join("stage");
    std::fs::create_dir(&stage)?;
    let mut staged=0u64;
    progress::report("Staging source files",0,Some(payload),progress::Unit::Bytes);
    for f in &prepared.files{
        progress::checkpoint()?;
        let dest=stage.join(f.archive.replace('/',"\\"));
        std::fs::create_dir_all(dest.parent().context("Invalid staging path")?)?;
        let mut input=progress::io_boundary(||File::open(&f.source))??;
        progress::checkpoint()?;
        let mut target=File::options().write(true).create_new(true).open(&dest)?;
        let mut hash=Sha256::new();
        let mut copied=0u64;
        let mut buf=vec![0u8;1024*1024];
        loop{
            let n=progress::io_boundary(||input.read(&mut buf))??;
            if n==0{break;}
            copied=copied.checked_add(n as u64).context("Size overflow")?;
            if copied>f.bytes{bail!("Source grew during staging: {}",f.archive);}
            target.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            staged=staged.checked_add(n as u64).context("Size overflow")?;
            progress::report("Staging source files",staged,Some(payload),progress::Unit::Bytes);
        }
        if copied!=f.bytes||format!("{:x}",hash.finalize())!=f.sha256{bail!("Source changed during staging: {}",f.archive);}
        target.sync_all()?;
    }
    // The script is embedded in the binary and receives data via environment variables.
    // No user path or label is interpolated into PowerShell source.
    let script=work.path().join("build.ps1");
    std::fs::write(&script,include_str!("imapi_image.ps1"))?;
    let image=output_work.path().join("image.iso");
    crate::storage::check_image_space(&scratch,&parent,0,usable)?;
    progress::stage("Building UDF filesystem");
    let (status,stderr)=progress::run_helper(crate::storage::helper_env(&mut Command::new("powershell.exe"),work.path())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
        .arg(&script)
        .env("DAS_STAGE",crate::storage::legacy_helper_path(&stage)).env("DAS_IMAGE",crate::storage::legacy_helper_path(&image)).env("DAS_STASH",crate::storage::legacy_helper_path(&stash))
        .env("DAS_LABEL",&prepared.label).env("DAS_MAX_BLOCKS",(usable/2048).to_string()),"DAS_IMAGE_PROGRESS ","Writing UDF image",progress::Unit::Bytes).context("Starting Windows IMAPI image helper")?;
    if !status.success(){bail!("IMAPI image generation failed: {}",String::from_utf8_lossy(&stderr));}
    let bytes=generated_image_size(&image)?;
    if bytes==0||bytes%2048!=0||bytes>usable{bail!("Generated image has invalid size or exceeds usable capacity: {bytes}");}
    // A hard link publishes the already flushed image without a second full copy.
    // Windows CreateHardLink fails if the destination exists. Unsupported
    // destination filesystems fail closed rather than replacing anything.
    // verify_udf already hashes the complete image before and after mounted
    // content verification and requires the hashes to match. Use its receipt
    // rather than surrounding that check with two more complete image reads.
    let verified=verify_udf(&prepared,&image)?;
    if verified.image_bytes!=bytes||generated_image_size(&image)?!=bytes{
        bail!("Generated image size changed during verification");
    }
    let receipt=ImageReceipt{number,label:prepared.label.clone(),bytes,sha256:verified.sha256,filesystem:"UDF 2.01".into(),output:final_path.clone(),verified_files:verified.files};
    // Prepare and flush metadata before publishing. Neither destination may
    // be overwritten; a late sidecar collision leaves the verified ISO
    // intact and reports the incomplete publication rather than deleting it.
    let metadata=if managed_path.is_some(){
        let record=ManagedImageRecord{managed_image_version:1,manifest:prepared,image_receipt:receipt.clone()};
        record.validate()?;
        let mut temp=tempfile::NamedTempFile::new_in(&parent)?;
        serde_json::to_writer_pretty(temp.as_file_mut(),&record)?;
        temp.as_file_mut().flush()?;
        temp.as_file().sync_all()?;
        Some(temp)
    }else{None};
    progress::stage("Publishing verified image");
    progress::checkpoint()?;
    publish_image(&image,&final_path)?;
    if let (Some(temp),Some(path))=(metadata,managed_path.as_ref()){
        temp.persist_noclobber(path).map_err(|e|e.error)
            .with_context(||format!("Verified ISO retained at {}; automatic manifest publication failed",final_path.display()))?;
    }
    Ok((receipt,managed_path))
}
#[cfg(not(windows))]
pub fn create_udf(_p:&Plan,_number:usize,_output:&Path)->Result<ImageReceipt>{
    bail!("Native IMAPI image creation requires Windows");
}

#[cfg(all(test,windows))]
mod native_tests{
    use super::*;
    #[test]
    fn native_udf_staging_cancellation_retains_no_output(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let src=t.path().join("source.bin");
        std::fs::write(&src,b"data").unwrap();
        let p=plan(&[Entry{source:src.clone(),archive:"source.bin".into(),bytes:4,sha256:None}],64*1024*1024,1024*1024,Strategy::Sequential).unwrap();
        let output=t.path().join("cancel.iso");
        let sidecar=managed_manifest_path(&output).unwrap();
        let flag=Arc::new(AtomicBool::new(true));
        let error=progress::cancellable(flag.clone(),||create_udf_managed(&p,1,&output)).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"));
        flag.store(false,Ordering::Relaxed);
        let cancel=flag.clone();
        let result=progress::cancellable(flag,||progress::scoped(move|event|{
            if event.stage=="Staging source files"&&event.done==4{cancel.store(true,Ordering::Relaxed);}
        },||create_udf_managed(&p,1,&output)));
        assert!(format!("{:#}",result.unwrap_err()).contains("cancelled"));
        assert!(!output.exists());
        assert!(!sidecar.exists());
        assert_eq!(std::fs::read(&src).unwrap(),b"data");
    }
    #[test]
    fn generated_image_size_preserves_cancellation_and_io_errors(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let image=t.path().join("image.iso");
        let missing=t.path().join("missing.iso");
        std::fs::write(&image,vec![0u8;2048]).unwrap();
        let flag=Arc::new(AtomicBool::new(true));
        for path in [&image,&missing]{
            let error=progress::cancellable(flag.clone(),||generated_image_size(path)).unwrap_err();
            assert!(format!("{error:#}").contains("cancelled"));
        }
        flag.store(false,Ordering::Relaxed);
        assert_eq!(progress::cancellable(flag.clone(),||generated_image_size(&image)).unwrap(),2048);
        let error=progress::cancellable(flag,||generated_image_size(&missing)).unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(),std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(&image).unwrap(),vec![0u8;2048]);
    }
    #[test]
    fn native_verification_preflight_honors_cancellation(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let src=t.path().join("source.bin");
        std::fs::write(&src,b"data").unwrap();
        let p=plan(&[Entry{source:src.clone(),archive:"source.bin".into(),bytes:4,sha256:None}],64*1024*1024,1024*1024,Strategy::Sequential).unwrap();
        let manifest=prepare(&p,1).unwrap();
        let missing=t.path().join("missing.iso");
        let flag=Arc::new(AtomicBool::new(true));
        let error=progress::cancellable(flag.clone(),||verify_udf(&manifest,&missing)).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"));
        let error=progress::cancellable(flag.clone(),||prepare_udf_for_native_write(&manifest,&missing)).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"));
        flag.store(false,Ordering::Relaxed);
        let error=progress::cancellable(flag,||verify_udf(&manifest,&missing)).unwrap_err();
        assert!(!format!("{error:#}").contains("cancelled"));
        assert!(!missing.exists());
        assert_eq!(std::fs::read(&src).unwrap(),b"data");
    }
    #[test]
    fn native_udf_image_smoke(){
        let tmp=tempfile::tempdir().unwrap();
        let src=tmp.path().join("source.bin");
        let payload:Vec<u8>=(0..65536).map(|i|(i%251) as u8).collect();
        std::fs::write(&src,&payload).unwrap();
        let empty=tmp.path().join("empty.bin");std::fs::write(&empty,[]).unwrap();
        let entries=vec![
            Entry{source:src.clone(),archive:"Media/音楽.bin".into(),bytes:payload.len() as u64,sha256:Some(digest(&src).unwrap())},
            Entry{source:empty,archive:"Media/empty.bin".into(),bytes:0,sha256:None}
        ];
        let p=plan(&entries,64*1024*1024,1024*1024,Strategy::Sequential).unwrap();
        let output=tmp.path().join("DISC_001.iso");
        let events=std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink=events.clone();
        let (receipt,manifest_path)=progress::scoped(move|event|sink.borrow_mut().push(event),||create_udf_managed(&p,1,&output)).expect("Native Windows IMAPI image generation");
        let original_metadata=std::fs::read(&manifest_path).unwrap();
        let persisted:PreparedDisc=serde_json::from_slice(&original_metadata).unwrap();
        check_planned_manifest(&p,&persisted).unwrap();
        assert_eq!(verify_udf(&persisted,&output).unwrap().sha256,receipt.sha256);
        for f in &persisted.files{
            let observed=crate::diagnostic::image_observation(&output,&persisted.label,f);
            assert_eq!(observed.status,"matches_manifest","{observed:?}");
        }
        let mut wrong=persisted.files[0].clone();wrong.sha256="0".repeat(64);
        assert_eq!(crate::diagnostic::image_observation(&output,&persisted.label,&wrong).status,"checksum_mismatch");
        wrong.archive="missing.bin".into();
        assert_eq!(crate::diagnostic::image_observation(&output,&persisted.label,&wrong).status,"missing");
        let locked_events=std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink=locked_events.clone();
        let (locked_bytes,guard,locked_path)=progress::scoped(move|event|sink.borrow_mut().push(event),||prepare_udf_for_native_write(&persisted,&output)).unwrap();
        assert_eq!(locked_bytes,receipt.bytes);
        assert_eq!(locked_path,output.canonicalize().unwrap());
        assert!(std::fs::OpenOptions::new().write(true).open(&output).is_err());
        assert!(std::fs::remove_file(&output).is_err());
        assert!(!locked_events.borrow().iter().any(|e|e.stage=="Hashing image before verification"));
        assert!(!locked_events.borrow().iter().any(|e|e.stage=="Hashing image after verification"));
        assert!(locked_events.borrow().iter().any(|e|e.stage=="Verifying mounted image files"));
        drop(guard);
        // Raw ISO checksum rejection belongs to the native pre-COM gate.
        let mut wrong=persisted.clone();wrong.files[0].sha256="0".repeat(64);
        assert!(prepare_udf_for_native_write(&wrong,&output).is_err());
        let (loaded,loaded_path)=load_managed_image(&output).unwrap().unwrap();
        assert_eq!(loaded_path,manifest_path);
        assert_eq!(loaded.sha256,receipt.sha256);
        assert!(create_udf_managed(&p,1,&output).is_err());
        assert_eq!(std::fs::read(&manifest_path).unwrap(),original_metadata);
        for stage in ["Hashing source files","Staging source files","Writing UDF image","Verifying mounted image files","Publishing verified image"]{
            assert!(events.borrow().iter().any(|e|e.stage==stage),"Missing progress stage: {stage}");
        }
        assert!(events.borrow().iter().any(|e|e.stage=="Writing UDF image"&&e.total==Some(receipt.bytes)&&e.done==receipt.bytes));
        // Regression: precisely two full raw-image hash passes during create,
        // one before and one after mounted content verification. No outer hashes.
        {
            let events=events.borrow();
            for stage in ["Hashing image before verification","Hashing image after verification"]{
                assert_eq!(events.iter().filter(|e|e.stage==stage&&e.total==Some(receipt.bytes)&&e.done==0).count(),1,"Unexpected number of {stage} starts");
                assert_eq!(events.iter().filter(|e|e.stage==stage&&e.total==Some(receipt.bytes)&&e.done==receipt.bytes).count(),1,"Unexpected number of {stage} completions");
            }
            for stage in ["Hashing generated image","Checking final image checksum"]{
                assert!(!events.iter().any(|e|e.stage==stage),"Redundant image pass: {stage}");
            }
        }
        assert_eq!(receipt.verified_files,entries.len());
        let jp=tmp.path().join("assignment-test.sqlite.daj");
        let journal=crate::jobs::Journal::create(&jp).unwrap();
        let project=crate::project::Project{plan:Some(p.clone()),capacities:p.discs.iter().map(|d|d.capacity).collect(),reserve:p.reserve,strategy:p.strategy,recording_history:Some(journal.snapshot(&jp).unwrap().link),prepared_images:vec![output.canonicalize().unwrap()],..Default::default()};
        let request=crate::batch::project_disc_request(&project,persisted.number).unwrap();
        assert_eq!(request.sha256,receipt.sha256);assert!(request.recorder.is_empty());
        let ready=crate::batch::project_readiness(&project).unwrap();
        assert_eq!(ready.discs.len(),1);assert!(ready.discs[0].request.is_some());
        let mut missing=project.clone();missing.prepared_images=vec![tmp.path().join("missing.iso")];
        let attention=crate::batch::project_readiness(&missing).unwrap();
        assert_eq!(attention.unavailable_images,1);assert!(attention.discs[0].request.is_none());
        let id=journal.begin_bound("fixture",&output,&receipt.sha256,&persisted).unwrap();
        journal.finish(id,true,"fixture").unwrap();
        assert!(crate::batch::project_disc_request(&project,persisted.number).is_err());
        assert!(crate::batch::project_readiness(&project).unwrap().discs[0].request.is_none());
        let mut manifest=prepare(&p,1).unwrap();
        manifest.files[0].sha256="0".repeat(64);
        let error=verify_udf(&manifest,&output).expect_err("Incorrect manifest checksum must fail");
        assert!(format!("{error:#}").contains("Checksum mismatch"),"Unexpected verification failure: {error:#}");
        let original=prepare(&p,1).unwrap();
        assert_eq!(verify_udf(&original,&output).unwrap().files,entries.len());
        assert_eq!(receipt.bytes,std::fs::metadata(&output).unwrap().len());
        assert_eq!(receipt.sha256,digest(&output).unwrap());
        assert_eq!(receipt.bytes%2048,0);
        assert!(receipt.bytes<=p.discs[0].capacity-p.reserve);
        let image=std::fs::read(&output).unwrap();
        assert!(image.windows(5).any(|w|w==b"NSR03"),"Missing UDF volume recognition marker");
        assert!(image.windows(32).enumerate().any(|(i,w)|w==&payload[..32] && image.get(i..i+payload.len())==Some(payload.as_slice())),"Missing exact fixture bytes");
        assert!(create_udf(&p,1,&output).is_err());
        assert_eq!(receipt.sha256,digest(&output).unwrap());
        assert_eq!(std::fs::read(&src).unwrap(),payload);
        assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|e|e.unwrap().file_name().to_string_lossy().starts_with("das-image-")));
    }
}


#[derive(Debug,Serialize)]
pub struct VerificationReceipt{
    pub files:usize,pub payload_bytes:u64,pub image_bytes:u64,pub sha256:String,
}
pub(crate) fn validate_manifest(p:&PreparedDisc)->Result<()>{
    if p.files.is_empty()||p.reserve>=p.capacity{bail!("Invalid prepared disc");}
    let entries:Vec<_>=p.files.iter().map(|f|Entry{source:f.source.clone(),archive:f.archive.clone(),bytes:f.bytes,sha256:Some(f.sha256.clone())}).collect();
    check_paths(&entries)?;
    let payload = p.files.iter().try_fold(0u64, |sum, f| sum.checked_add(f.bytes).context("Manifest payload size overflow"))?;
    if payload > p.capacity - p.reserve { bail!("Manifest payload exceeds usable capacity"); }
    if p.files.iter().any(|f|f.sha256.len()!=64||!f.sha256.bytes().all(|b|b.is_ascii_hexdigit())){bail!("Invalid manifest checksum");}
    Ok(())
}
#[cfg(windows)]
pub fn verify_udf(p:&PreparedDisc,image:&Path)->Result<VerificationReceipt>{
    progress::checkpoint()?;
    validate_manifest(p)?;
    let image=progress::io_boundary(||image.canonicalize())??;
    let bytes=checked_image_size(p,&image)?;
    let sha256=digest_stage(&image,"Hashing image before verification",bytes)?;
    verify_mounted_files(p,&image)?;
    if digest_stage(&image,"Hashing image after verification",bytes)?!=sha256{bail!("Image changed during verification");}
    let payload_bytes=p.files.iter().try_fold(0u64,|sum,f|sum.checked_add(f.bytes).context("Payload size overflow"))?;
    progress::checkpoint()?;
    Ok(VerificationReceipt{files:p.files.len(),payload_bytes,image_bytes:bytes,sha256})
}
/// Mounted contents only. Native writer must compare approved raw ISO
/// checksum before COM access. Keep the returned handle alive.
#[cfg(windows)]
pub(crate) fn prepare_udf_for_native_write(p:&PreparedDisc,image:&Path)->Result<(u64,File,PathBuf)>{
    use std::os::windows::fs::OpenOptionsExt;
    progress::checkpoint()?;
    validate_manifest(p)?;
    let image=progress::io_boundary(||image.canonicalize())??;
    let guard=progress::io_boundary(||std::fs::OpenOptions::new().read(true).share_mode(1).open(&image))??;
    let bytes=checked_image_size(p,&image)?;
    verify_mounted_files(p,&image)?;
    if progress::io_boundary(||guard.metadata())??.len()!=bytes{bail!("Guarded image length changed");}
    progress::checkpoint()?;
    Ok((bytes,guard,image))
}
#[cfg(windows)]
fn checked_image_size(p:&PreparedDisc,image:&Path)->Result<u64>{
    let meta=progress::io_boundary(||std::fs::metadata(image))??;
    let bytes=meta.len();
    if !meta.is_file()||bytes==0||bytes%2048!=0||bytes>p.capacity-p.reserve{bail!("Invalid image size");}
    Ok(bytes)
}
#[cfg(windows)]
fn verify_mounted_files(p:&PreparedDisc,image:&Path)->Result<()>{
    use std::process::Command;
    let work=crate::storage::helper_temp("das-verify-")?;
    let script=work.path().join("verify.ps1");
    let manifest=work.path().join("manifest.json");
    std::fs::write(&script,include_str!("imapi_verify.ps1"))?;
    std::fs::write(&manifest,serde_json::to_vec(p)?)?;
    progress::stage("Mounting image for content verification");
    let (status,stderr)=progress::run_helper(crate::storage::helper_env(&mut Command::new("powershell.exe"),work.path())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"])
        .arg(&script).env("DAS_VERIFY_IMAGE",&image).env("DAS_VERIFY_MANIFEST",&manifest),"DAS_VERIFY_BYTES ","Verifying mounted image files",progress::Unit::Bytes).context("Starting mounted image verifier")?;
    if !status.success(){bail!("Mounted image verification failed: {}",String::from_utf8_lossy(&stderr));}
    Ok(())
}
#[cfg(not(windows))]
pub fn verify_udf(_p:&PreparedDisc,_image:&Path)->Result<VerificationReceipt>{
    bail!("Mounted UDF verification requires Windows")
}

#[cfg(test)]
#[test]
fn manifest_payload_capacity_and_overflow() {
    let file = |archive: &str, bytes| PreparedFile {
        source: "unused".into(), archive: archive.into(), bytes, sha256: "a".repeat(64),
    };
    let mut p = PreparedDisc {
        number: 1, label: "DISC_001".into(), capacity: 4096, estimated_used: 2048,
        reserve: 2048, files: vec![file("a", 2048), file("b", 0)],
    };
    assert!(validate_manifest(&p).is_ok());
    p.files[1].bytes = 1;
    assert!(validate_manifest(&p).is_err());
    p.capacity = u64::MAX;
    p.reserve = 0;
    p.files[0].bytes = u64::MAX;
    assert!(validate_manifest(&p).is_err());
}

// Flush the verified image before publication; never fall back to an overwriting copy.
#[cfg(any(windows,test))]
fn publish_image(image:&Path, destination:&Path)->Result<()> {
    File::options().read(true).write(true).open(image)?.sync_all()?;
    std::fs::hard_link(image,destination).context("Publishing image requires hard-link support on the destination filesystem (NTFS recommended)")?;
    Ok(())
}
#[cfg(test)]
#[test]
fn publication_preserves_existing_destination_and_staged_bytes(){
    let tmp=tempfile::tempdir().unwrap();
    let staged=tmp.path().join("staged.iso");
    let dest=tmp.path().join("published.iso");
    std::fs::write(&staged,b"verified").unwrap();
    std::fs::write(&dest,b"existing").unwrap();
    assert!(publish_image(&staged,&dest).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(),b"existing");
    assert_eq!(std::fs::read(&staged).unwrap(),b"verified");
    let fresh=tmp.path().join("fresh.iso");
    publish_image(&staged,&fresh).unwrap();
    std::fs::remove_file(&staged).unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(),b"verified");
}

#[cfg(test)]
#[test]fn managed_receipt_discovery_validates_identity_without_hashing_image(){
    let dir=tempfile::tempdir().unwrap();
    let image=dir.path().join("fixture.iso");
    std::fs::write(&image,vec![0u8;2048]).unwrap();
    assert!(load_managed_image(&image).unwrap().is_none());
    let path=managed_manifest_path(&image).unwrap();
    let mut record=ManagedImageRecord{
        managed_image_version:1,
        manifest:PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,estimated_used:2048,reserve:0,
            files:vec![PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:"a".repeat(64)}]},
        image_receipt:ImageReceipt{number:1,label:"DISC_001".into(),bytes:2048,sha256:"b".repeat(64),filesystem:"UDF 2.01".into(),output:image.canonicalize().unwrap(),verified_files:1},
    };
    std::fs::write(&path,serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(load_managed_image(&image).unwrap().unwrap().0.sha256,"b".repeat(64));
    assert!(assignment_receipt(&record.manifest,&image,&"b".repeat(64)).unwrap().is_some());
    assert!(assignment_receipt(&record.manifest,&image,&"c".repeat(64)).is_err());
    let mut wrong=record.manifest.clone();wrong.files[0].sha256="c".repeat(64);
    assert!(assignment_receipt(&wrong,&image,&"b".repeat(64)).is_err());
    // Same-sized payload modification is intentionally NOT detected by a
    // metadata-only preview; the existing mandatory burn verification does it.
    std::fs::write(&image,vec![1u8;2048]).unwrap();
    assert!(assignment_receipt(&record.manifest,&image,&"b".repeat(64)).unwrap().is_some());
    std::fs::write(&image,vec![0u8;4096]).unwrap();
    assert!(load_managed_image(&image).is_err());
    std::fs::write(&image,vec![0u8;2048]).unwrap();
    record.image_receipt.sha256="bad".into();
    std::fs::write(&path,serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(load_managed_image(&image).is_err());
    record.image_receipt.sha256="b".repeat(64);
    record.image_receipt.output=dir.path().join("other.iso");
    std::fs::write(&path,serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(load_managed_image(&image).is_err());
}

#[cfg(test)]
#[test]fn prepared_manifest_bound_to_saved_disc(){
    let t=tempfile::tempdir().unwrap();let f=t.path().join("fixture.bin");std::fs::write(&f,b"sample").unwrap();
    let p=plan(&[Entry{source:f.clone(),archive:"fixture.bin".into(),bytes:6,sha256:Some(digest(&f).unwrap())}],100_000_000,0,Strategy::Sequential).unwrap();
    let mut m=prepare(&p,1).unwrap();assert!(check_planned_manifest(&p,&m).is_ok());
    m.files[0].sha256="0".repeat(64);assert!(check_planned_manifest(&p,&m).is_err());
    let mut m=prepare(&p,1).unwrap();m.label="WRONG".into();assert!(check_planned_manifest(&p,&m).is_err());
    let mut m=prepare(&p,1).unwrap();m.files[0].source="other.bin".into();assert!(check_planned_manifest(&p,&m).is_err());
}
