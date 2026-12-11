use super::*;
use std::io::{BufReader,BufWriter,Write};

pub const PROJECT_VERSION:u32=1;
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Project {
    pub version:u32,
    pub name:String,
    pub sources:Vec<PathBuf>,
    /// Explicit opt-in; older projects and new sources are static until selected.
    #[serde(default)]
    pub refreshable_sources:Vec<PathBuf>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub subtree_refresh:Vec<crate::refresh::SubtreePolicy>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub source_selection:Vec<crate::refresh::SourceSelectionRule>,
    /// Owner declarations, not evidence of a recorder write or verification.
    #[serde(default)]
    pub manual_archive:Vec<crate::manual_archive::Mark>,
    #[serde(default)]
    pub media_connections:Vec<crate::media::ConnectionSettings>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub media_http_trust:Vec<crate::media::HttpTrust>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub media_retry_seconds:Option<u16>,
    /// Explicitly appended media entries must survive a folder-only rescan.
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub media_appended:Vec<Entry>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub media_provenance:Vec<crate::media_append::Provenance>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub media_relocations:Vec<crate::media_append::Relocation>,
    pub extensions:Vec<String>,
    pub exclusions:Vec<String>,
    pub hash:bool,
    pub capacities:Vec<u64>,
    pub reserve:u64,
    pub strategy:Strategy,
    pub naming_pattern:String,
    pub inventory:Option<Inventory>,
    pub plan:Option<Plan>,
    #[serde(default)]
    pub storage:crate::storage::Settings,
    #[serde(default)]
    pub recording_history:Option<crate::jobs::Link>,
    // References only. Missing or stale files remain visible; they are
    // checked against the current plan when selected for recording.
    #[serde(default)]
    pub prepared_images:Vec<PathBuf>,
}
impl Default for Project {
    fn default()->Self{Self{version:PROJECT_VERSION,name:"Untitled archive".into(),sources:vec![],refreshable_sources:vec![],subtree_refresh:vec![],source_selection:vec![],manual_archive:vec![],media_connections:vec![],media_http_trust:vec![],media_retry_seconds:None,media_appended:vec![],media_provenance:vec![],media_relocations:vec![],extensions:vec![],exclusions:vec![],hash:false,capacities:vec![50_000_000_000],reserve:50_000_000,strategy:Strategy::Hybrid,naming_pattern:"DISC_{n:03}".into(),inventory:None,plan:None,storage:Default::default(),recording_history:None,prepared_images:vec![]}}
}
impl Project {
    pub fn validate(&self)->Result<()>{
        self.storage.validate()?;
        crate::manual_archive::validate(&self.manual_archive)?;
        crate::media::validate_connections(&self.media_connections)?;
        crate::media::validate_http_trust(&self.media_http_trust,&self.media_connections)?;
        if self.media_retry_seconds.is_some_and(|n|n>120){bail!("Network retry budget must be 0 to 120 seconds");}
        let mut media_names=HashSet::new();
        let mut media_by_archive=HashMap::new();
        for entry in &self.media_appended{
            if !media_names.insert(entry.archive.to_lowercase())||!entry.source.is_absolute()||
                !entry.sha256.as_ref().is_some_and(|h|h.len()==64&&h.bytes().all(|b|b.is_ascii_hexdigit())){
                bail!("Explicit media additions must remain in saved inventory; use the media workflow to reconcile");
            }
            media_by_archive.insert(entry.archive.as_str(),entry);
        }
        let mut inventory_by_archive:HashMap<&str,Vec<&Entry>>=HashMap::new();
        if !self.media_appended.is_empty(){
            if let Some(inventory)=&self.inventory{
                for entry in &inventory.files{inventory_by_archive.entry(entry.archive.as_str()).or_default().push(entry);}
            }
        }
        for entry in crate::media_append::active_entries(&self.media_appended,&self.media_relocations)?{
            if !inventory_by_archive.get(entry.archive.as_str()).is_some_and(|rows|rows.iter().any(|e|**e==entry)){bail!("Active media entry absent from inventory");}
        }
        for relocation in &self.media_relocations{
            let pr=&relocation.observed;pr.settings.validate()?;
            if pr.observation_id<=0||pr.file_id==0||pr.parent_id==0||pr.remote_path.is_empty()||!pr.entry.source.is_absolute(){bail!("Invalid relocation provenance");}
        }
        let mut provenance_names=HashSet::new();
        for pr in &self.media_provenance{
            pr.settings.validate()?;
            if pr.observation_id<=0||pr.file_id==0||pr.parent_id==0||!provenance_names.insert(pr.entry.archive.to_lowercase())||
                media_by_archive.get(pr.entry.archive.as_str()).copied()!=Some(&pr.entry)||pr.remote_path.is_empty(){bail!("Invalid saved media source provenance");}
            if let Some(prior)=&pr.supersedes{
                if prior==&pr.entry.archive||!media_by_archive.contains_key(prior.as_str()){bail!("Invalid previous version reference");}
            }
        }
        crate::refresh::validate_policies(&self.sources,&self.subtree_refresh)?;
        crate::refresh::validate_selection(&self.sources,&self.source_selection)?;
        let mut refresh=HashSet::new();
        for root in &self.refreshable_sources{
            if !self.sources.contains(root)||!refresh.insert(root){bail!("Refresh policy references an absent or repeated source");}
        }
        let mut paths=HashSet::new();
        for path in &self.prepared_images{
            if !path.is_absolute()||!path.extension().is_some_and(|e|e.eq_ignore_ascii_case("iso"))
                ||!paths.insert(path.to_string_lossy().to_lowercase()){
                bail!("Invalid or repeated prepared image reference");
            }
        }
        if let Some(link)=&self.recording_history{link.validate()?;}
        if self.version!=PROJECT_VERSION{bail!("Unsupported project version {}",self.version);}
        if self.name.trim().is_empty(){bail!("Project name cannot be empty");}
        if self.capacities.is_empty()||self.capacities.iter().any(|&c|c<=self.reserve){bail!("Invalid project capacities");}
        if let Some(p)=&self.plan{
            editing::validate(p)?;
            if p.reserve!=self.reserve||p.strategy!=self.strategy{bail!("Plan settings disagree with project settings");}
            if let Some(i)=&self.inventory{
                if !i.errors.is_empty(){bail!("Planned inventory contains scan errors");}
                let mut inventory=HashMap::new();
                for f in &i.files{if inventory.insert(f.archive.as_str(),f).is_some(){bail!("Repeated inventory entry");}}
                for f in p.discs.iter().flat_map(|d|&d.files).chain(&p.oversized){
                    if inventory.remove(f.archive.as_str())!=Some(f){bail!("Plan entry differs from inventory: {}",f.archive);}
                }
                if inventory.values().any(|f|!crate::manual_archive::declared(&self.manual_archive,f)){bail!("Plan omits inventory files without external archive declarations");}
            }
        }
        Ok(())
    }
}
/// Normalize a user-chosen project filename, without modifying the parent directory.
pub fn normalized_save_path(path:&Path)->Result<PathBuf>{
    crate::file_kind::Kind::Project.normalize(path)
}
// Explicit Save As remains non-overwriting, including CLI callers.
pub fn save(path:&Path,p:&Project)->Result<()>{
    save_new_revision(path,p).map(|_|())
}
fn revision_token(bytes:&[u8])->String{format!("{:x}",Sha256::digest(bytes))}
fn parent_dir(path:&Path)->&Path{
    path.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}
// Serialize the identical pretty JSON format directly into a durable
// temporary file rather than retaining a second full project byte vector.
fn flushed_project(parent:&Path,p:&Project)->Result<(tempfile::NamedTempFile,String)>{
    progress::checkpoint()?;
    let mut tmp=tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut out=BufWriter::with_capacity(64*1024,tmp.as_file_mut());
        serde_json::to_writer_pretty(&mut out,p)?;
        out.flush()?;
    }
    progress::checkpoint()?;
    tmp.as_file().sync_all()?;
    let mut input=BufReader::new(tmp.reopen()?);
    let mut hash=Sha256::new();let mut chunk=[0u8;64*1024];
    loop{
        progress::checkpoint()?;
        let n=input.read(&mut chunk)?;if n==0{break;}
        hash.update(&chunk[..n]);
    }
    Ok((tmp,format!("{:x}",hash.finalize())))
}
/// Exact byte comparison with bounded scratch space, not hash equality alone.
fn reader_matches(mut input:impl Read,expected:&[u8])->Result<bool>{
    let mut chunk=[0u8;64*1024];
    for part in expected.chunks(chunk.len()){
        progress::checkpoint()?;
        match input.read_exact(&mut chunk[..part.len()]){
            Ok(())=>{},
            Err(e) if e.kind()==std::io::ErrorKind::UnexpectedEof=>return Ok(false),
            Err(e)=>return Err(e.into()),
        }
        if &chunk[..part.len()]!=part{return Ok(false);}
    }
    let mut tail=[0u8;1];Ok(input.read(&mut tail)?==0)
}
pub fn save_new_revision(path:&Path,p:&Project)->Result<String>{
    p.validate()?;
    let (tmp,token)=flushed_project(parent_dir(path),p)?;
    progress::checkpoint()?;
    tmp.persist_noclobber(path).map_err(|e|e.error)?;
    Ok(token)
}
/// Create a brand-new managed project with its own durable journal.
/// Never infer that a legacy project lacking a link has no recording history.
pub fn create_managed(path:&Path,p:&Project)->Result<()>{
    p.validate()?;
    if p.recording_history.is_some()||p.inventory.is_some()||p.plan.is_some()||!p.sources.is_empty(){
        bail!("Create a managed project from an empty workspace; link the original journal for an existing archive");
    }
    create_managed_from_selection(path,p)
}
/// Create a fresh journal for an explicitly new, unscanned selection draft.
/// Never use this to adopt an existing project or any archive evidence.
pub fn create_managed_from_selection(path:&Path,p:&Project)->Result<()>{
    p.validate()?;
    if p.recording_history.is_some()||p.inventory.is_some()||p.plan.is_some()||!p.manual_archive.is_empty()||!p.media_appended.is_empty()||!p.media_provenance.is_empty()||!p.media_relocations.is_empty()||!p.prepared_images.is_empty(){
        bail!("New managed selection must not contain archive evidence; link the original journal for an existing archive");
    }
    match std::fs::symlink_metadata(path){
        Ok(_)=>bail!("Project already exists"),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into()),
    }
    let mut name=path.file_name().context("Invalid project filename")?.to_os_string();
    name.push(".jobs.sqlite.daj");
    let journal_path=path.with_file_name(name);
    let journal=crate::jobs::Journal::create(&journal_path)?;
    let mut project=p.clone();
    project.recording_history=Some(journal.snapshot(&journal_path)?.link);
    save_new_revision(path,&project).with_context(||format!("Project creation failed; journal retained at {}",journal_path.display()))?;
    Ok(())
}
fn read_revision(path:&Path)->Result<Vec<u8>>{
    let meta=std::fs::symlink_metadata(path)?;
    if redirected(&meta)||!meta.is_file(){bail!("Project must be a regular non-redirected file");}
    Ok(std::fs::read(path)?)
}
/// Read only the exact-byte revision of an already validated snapshot.
/// This is not a project parser or a substitute for validation on load/save.
pub(crate) fn saved_revision_token(path:&Path)->Result<String>{
    progress::checkpoint()?;
    let meta=progress::io_boundary(||std::fs::symlink_metadata(path))??;
    if redirected(&meta)||!meta.is_file(){bail!("Project must be a regular non-redirected file");}
    let input=progress::io_boundary(||File::open(path))??;
    streamed_revision_reader(input)
}
fn streamed_revision_reader(mut input:impl Read)->Result<String>{
    let mut hash=Sha256::new();let mut chunk=[0u8;64*1024];
    loop{
        let n=progress::io_boundary(||input.read(&mut chunk))??;
        if n==0{break;}
        hash.update(&chunk[..n]);
    }
    progress::checkpoint()?;
    Ok(format!("{:x}",hash.finalize()))
}
#[cfg(test)]
#[test]
fn streamed_revision_cancels_during_read_and_preserves_io_errors(){
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    struct CancelReader{flag:Arc<AtomicBool>,reads:usize}
    impl Read for CancelReader{
        fn read(&mut self,buf:&mut [u8])->std::io::Result<usize>{
            self.reads+=1;
            if self.reads==2{
                self.flag.store(true,Ordering::Relaxed);
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted,"synthetic interrupted read"));
            }
            buf.fill(42);Ok(buf.len())
        }
    }
    let flag=Arc::new(AtomicBool::new(false));
    let mut reader=CancelReader{flag:flag.clone(),reads:0};
    let err=progress::cancellable(flag,||streamed_revision_reader(&mut reader)).unwrap_err();
    assert_eq!(reader.reads,2);assert!(err.to_string().contains("cancelled"));
    struct FailedReader;
    impl Read for FailedReader{
        fn read(&mut self,_:&mut [u8])->std::io::Result<usize>{
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,"synthetic revision read failure"))
        }
    }
    assert!(streamed_revision_reader(FailedReader).unwrap_err().to_string().contains("synthetic revision read failure"));
}
#[cfg(test)]
#[test]
fn streamed_revision_rejects_redirected_file(){
    let t=tempfile::tempdir().unwrap();
    let path=t.path().join("actual.json.das");let link=t.path().join("linked.json.das");
    save_new_revision(&path,&Project::default()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&path,&link).unwrap();
    #[cfg(windows)]
    if let Err(e)=std::os::windows::fs::symlink_file(&path,&link){
        if e.raw_os_error()==Some(1314)||e.kind()==std::io::ErrorKind::PermissionDenied{
            println!("STREAMED_REVISION_REDIRECT_SKIPPED: symlink privilege unavailable");return;
        }
        panic!("Could not create test symlink: {}",e);
    }
    assert!(saved_revision_token(&link).unwrap_err().to_string().contains("non-redirected"));
}
#[cfg(test)]
#[test]
fn streamed_revision_matches_exact_bytes_and_rejects_changed_or_invalid_path(){
    let t=tempfile::tempdir().unwrap();
    let path=t.path().join("project.json.das");
    let rev=save_new_revision(&path,&Project::default()).unwrap();
    assert_eq!(saved_revision_token(&path).unwrap(),rev);
    assert_eq!(saved_revision_token(&path).unwrap(),load_revision(&path).unwrap().1);
    let mut bytes=std::fs::read(&path).unwrap();
    bytes.extend(std::iter::repeat(b' ').take(150_000));
    std::fs::write(&path,&bytes).unwrap();
    assert_eq!(saved_revision_token(&path).unwrap(),revision_token(&bytes));
    assert_ne!(saved_revision_token(&path).unwrap(),rev);
    assert!(saved_revision_token(t.path()).is_err());
    assert!(saved_revision_token(&t.path().join("missing")).is_err());
    let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    assert!(progress::cancellable(flag,||saved_revision_token(&path)).unwrap_err().to_string().contains("cancelled"));
}
pub fn load_revision(path:&Path)->Result<(Project,String)>{
    let bytes=read_revision(path)?;
    let p:Project=serde_json::from_slice(&bytes)?;
    p.validate()?;
    Ok((p,revision_token(&bytes)))
}
// Cooperating Studio sessions cannot race a replacement. A stale lock after
// a crash fails closed; it must be inspected before manual removal.
struct RevisionLock{path:PathBuf,handle:Option<File>}
impl RevisionLock{
    fn acquire(path:&Path)->Result<Self>{
        let mut name=path.file_name().context("Invalid project filename")?.to_os_string();
        name.push(".autosave.lock");
        let path=path.with_file_name(name);
        let handle=File::options().write(true).create_new(true).open(&path)
            .context("Project save lock exists or cannot be acquired; inspect the existing lock")?;
        Ok(Self{path,handle:Some(handle)})
    }
}
impl Drop for RevisionLock{
    fn drop(&mut self){
        drop(self.handle.take());
        let _=std::fs::remove_file(&self.path);
    }
}
/// Save changes to the open project. Preserve an exact-byte backup before
/// atomic replacement. Never overwrite an externally changed revision or
/// discard its existing recording-history identity. The lock coordinates
/// Studio writers, not arbitrary external programs.

// Prevent generic plan edits from invalidating recorded or prepared discs.
// Permit explicit lock/unlock on an otherwise identical assignment.
fn same_assignment(a:&Disc,b:&Disc)->bool{
    a.number==b.number&&a.label==b.label&&a.capacity==b.capacity&&a.estimated_used==b.estimated_used&&a.files==b.files
}
fn present(path:&Path)->Result<bool>{
    match std::fs::symlink_metadata(path){Ok(_)=>Ok(true),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),Err(e)=>Err(e.into())}
}
fn protect_plan(path:&Path,old:&Project,next:&Project)->Result<()>{
    if !next.media_relocations.starts_with(&old.media_relocations){bail!("Cannot discard media relocation history");}
    // Index by exact archive identity, then compare the complete saved
    // record. Preserve the old contains semantics even for repeated keys.
    let mut provenance:HashMap<&str,Vec<&crate::media_append::Provenance>>=HashMap::new();
    for pr in &next.media_provenance{provenance.entry(pr.entry.archive.as_str()).or_default().push(pr);}
    for pr in &old.media_provenance{
        if !provenance.get(pr.entry.archive.as_str()).is_some_and(|rows|rows.contains(&pr)){bail!("Cannot discard saved media source provenance");}
    }
    let mut additions:HashMap<&str,Vec<&Entry>>=HashMap::new();
    for entry in &next.media_appended{additions.entry(entry.archive.as_str()).or_default().push(entry);}
    for entry in &old.media_appended{
        if !additions.get(entry.archive.as_str()).is_some_and(|rows|rows.contains(&entry)){bail!("Cannot discard explicit media additions from this saved project");}
    }
    if old.prepared_images.iter().any(|img|!next.prepared_images.contains(img)){bail!("Cannot discard prepared image references from this saved project");}
    let Some(prior)=&old.plan else{return Ok(());};
    let mut assignments:HashMap<usize,Vec<&Disc>>=HashMap::new();
    if let Some(plan)=next.plan.as_ref().filter(|p|p.reserve==prior.reserve){
        for d in &plan.discs{assignments.entry(d.number).or_default().push(d);}
    }
    let changed:Vec<_>=prior.discs.iter().filter(|d|!assignments.get(&d.number).is_some_and(|rows|rows.iter().any(|n|same_assignment(d,n)))).collect();
    if changed.is_empty(){return Ok(());}
    if changed.iter().any(|d|d.locked){bail!("Unlock a pending disc separately before changing its assignment");}
    let history=old.recording_history.as_ref().map(|l|l.snapshot()).transpose()?;
    let mut prepared=Vec::new();
    for path in &old.prepared_images{
        let (receipt,_)=crate::image::load_managed_image(path)?.context("Prepared image metadata unavailable; inspect before editing plan")?;
        prepared.push(receipt);
    }
    let dir=crate::image::project_image_directory(path,&old.storage)?;
    match std::fs::symlink_metadata(&dir){
        Ok(m) if redirected(&m)||!m.is_dir()=>bail!("Project image directory invalid"),
        Err(e) if e.kind()!=std::io::ErrorKind::NotFound=>return Err(e.into()),_=>{}
    }
    for d in changed{
        if history.as_ref().is_some_and(|h|!crate::jobs::planned_status(d,prior.reserve,&h.records,false).pending())
            ||prepared.iter().any(|r|r.number==d.number||r.label.eq_ignore_ascii_case(&d.label)){
            bail!("Cannot change recorded, uncertain or prepared disc {}",d.label);
        }
        let iso=dir.join(format!("{}.iso",d.label));
        if present(&iso)?||present(&crate::file_kind::Kind::Manifest.normalize(&iso)?)?{bail!("Existing image or manifest protects disc {}",d.label);}
    }
    Ok(())
}

pub fn save_revision(path:&Path,expected:&str,p:&Project)->Result<String>{
    p.validate()?;
    let _lock=RevisionLock::acquire(path)?;
    let prior=read_revision(path)?;
    if revision_token(&prior)!=expected{bail!("Project changed outside this session; reopen or Save As instead");}
    let old:Project=serde_json::from_slice(&prior)?;
    old.validate()?;
    if old.recording_history.is_some()&&old.recording_history!=p.recording_history{
        bail!("Cannot replace or remove existing project recording history");
    }
    protect_plan(path,&old,p)?;
    // The GUI draft check is not a save authorization: another session may
    // have started an observation since then, without changing project JSON.
    let retained:HashSet<_>=p.media_connections.iter().map(|c|c.instance.to_ascii_lowercase()).collect();
    let removed:Vec<_>=old.media_connections.iter().map(|c|c.instance.to_ascii_lowercase()).filter(|id|!retained.contains(id)).collect();
    if removed.iter().any(|id|old.media_provenance.iter().any(|v|v.settings.instance.eq_ignore_ascii_case(id))
        ||old.media_relocations.iter().any(|v|v.observed.settings.instance.eq_ignore_ascii_case(id))){
        bail!("Cannot remove a provider with saved archive provenance");
    }
    drop(old);
    // Only actual membership removal needs the observation writer lock.
    // Hold it through final replacement, including the absent-sidecar case.
    crate::media_inventory::without_instances_history(path,&removed,||persist_revision(path,&prior,p))
}
fn persist_revision(path:&Path,prior:&[u8],p:&Project)->Result<String>{
    let parent=parent_dir(path);
    let (tmp,token)=flushed_project(parent,p)?;
    if reader_matches(tmp.reopen()?,prior)?{return Ok(token);}
    progress::checkpoint()?;
    let mut backup=tempfile::Builder::new().prefix("das-project-backup-").suffix(".json.das").tempfile_in(parent)?;
    backup.as_file_mut().write_all(prior)?;
    backup.as_file_mut().flush()?;
    backup.as_file().sync_all()?;
    let (_backup_handle,backup_path)=backup.keep().map_err(|e|e.error)?;
    let meta=std::fs::symlink_metadata(path)?;
    if redirected(&meta)||!meta.is_file()||!reader_matches(File::open(path)?,prior)?{bail!("Project changed during save; backup retained at {}",backup_path.display());}
    progress::checkpoint()?;
    tmp.persist(path).map_err(|e|e.error).with_context(||format!("Project replacement failed; backup retained at {}",backup_path.display()))?;
    Ok(token)
}
pub fn load(path:&Path)->Result<Project>{
    let p:Project=serde_json::from_reader(BufReader::new(File::open(path)?))?;
    p.validate()?;Ok(p)
}
#[cfg(test)]
mod tests{
    use super::*;
    fn sample()->Project{
        let files=vec![Entry{source:"source.mkv".into(),archive:"Media/source.mkv".into(),bytes:20000,sha256:None}];
        let mut p=Project::default();
        p.inventory=Some(Inventory{files:files.clone(),..Default::default()});
        p.plan=Some(plan_mixed(&files,&p.capacities,p.reserve,p.strategy).unwrap());
        editing::set_lock(p.plan.as_mut().unwrap(),1,true).unwrap();p
    }
    #[test]fn service_and_refresh_configuration_preserve_existing_locked_plan(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("archive.json.das");
        let mut p=sample();let source=dir.path().join("source");std::fs::create_dir_all(&source).unwrap();
        p.sources.push(source.clone());
        save(&path,&p).unwrap();let (mut next,revision)=load_revision(&path).unwrap();
        let before=serde_json::to_vec(&next.plan).unwrap();
        let c=crate::media::ConnectionSettings{instance:"fixture".into(),service:crate::media::Service::Sonarr,base_url:"http://example.invalid".into(),scope:crate::media::Scope::Selected{roots:vec![],parent_ids:vec![1]},mappings:vec![]};
        next.media_http_trust.push(crate::media::HttpTrust::for_connection(&c));next.media_connections.push(c);
        next.subtree_refresh.push(crate::refresh::SubtreePolicy{source,relative:"show/season".into(),refresh:true});
        save_revision(&path,&revision,&next).unwrap();
        let restored=load(&path).unwrap();assert_eq!(serde_json::to_vec(&restored.plan).unwrap(),before);
        assert_eq!(restored.media_connections,next.media_connections);assert_eq!(restored.media_http_trust,next.media_http_trust);
        assert_eq!(restored.subtree_refresh,next.subtree_refresh);
    }
    #[test]fn roundtrip_and_no_clobber(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("archive.json.das");
        let p=sample();save(&path,&p).unwrap();let before=std::fs::read(&path).unwrap();
        let q=load(&path).unwrap();assert_eq!(serde_json::to_value(&p).unwrap(),serde_json::to_value(&q).unwrap());
        assert!(save(&path,&Project::default()).is_err());assert_eq!(std::fs::read(&path).unwrap(),before);
    }
    #[test]fn managed_new_project_creates_and_preserves_journal(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("archive.json.das");
        let p=Project::default();
        create_managed(&path,&p).unwrap();
        let link=load(&path).unwrap().recording_history.unwrap();
        assert!(link.snapshot().unwrap().records.is_empty());
        assert!(create_managed(&path,&p).is_err());
        assert_eq!(load(&path).unwrap().recording_history,Some(link.clone()));
        let other=t.path().join("existing.json.das");
        let occupied=t.path().join("existing.json.das.jobs.sqlite.daj");
        std::fs::write(&occupied,b"existing evidence").unwrap();
        assert!(create_managed(&other,&p).is_err());
        assert!(!other.exists());assert_eq!(std::fs::read(occupied).unwrap(),b"existing evidence");
    }
    #[test]fn managed_selection_draft_preserves_sources_and_never_replaces_evidence(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();let path=root.join("fresh.json.das");
        let source=root.join("not-yet-scanned");
        let mut p=Project::default();p.sources.push(source.clone());p.refreshable_sources.push(source.clone());
        p.source_selection.push(crate::refresh::SourceSelectionRule{source:source.clone(),relative:"excluded".into(),include:false});
        let c=crate::media::ConnectionSettings{instance:"fixture".into(),service:crate::media::Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![]};
        p.media_connections.push(c);
        assert!(create_managed(&path,&p).is_err());assert!(!path.exists());
        create_managed_from_selection(&path,&p).unwrap();
        let mut actual=load(&path).unwrap();let link=actual.recording_history.take().unwrap();
        assert!(link.snapshot().unwrap().records.is_empty());
        assert_eq!(serde_json::to_value(&actual).unwrap(),serde_json::to_value(&p).unwrap());
        let bytes=std::fs::read(&path).unwrap();
        assert!(create_managed_from_selection(&path,&p).is_err());assert_eq!(std::fs::read(&path).unwrap(),bytes);
        let rejected=root.join("rejected.json.das");
        p.inventory=Some(Inventory::default());assert!(create_managed_from_selection(&rejected,&p).is_err());
        p.inventory=None;p.prepared_images.push(root.join("existing.iso"));assert!(create_managed_from_selection(&rejected,&p).is_err());
        p.prepared_images.clear();p.recording_history=Some(link);assert!(create_managed_from_selection(&rejected,&p).is_err());
        assert!(!rejected.exists());assert!(!root.join("rejected.json.das.jobs.sqlite.daj").exists());
        let occupied=root.join("occupied.json.das.jobs.sqlite.daj");std::fs::write(&occupied,b"existing evidence").unwrap();
        p.recording_history=None;assert!(create_managed_from_selection(&root.join("occupied.json.das"),&p).is_err());assert_eq!(std::fs::read(occupied).unwrap(),b"existing evidence");
    }
    #[test]fn prepared_image_references_survive_reopen_and_legacy_load(){
        let t=tempfile::tempdir().unwrap();
        let path=t.path().join("project.json.das");
        let mut p=Project::default();
        p.prepared_images=vec![t.path().join("DISC_001.iso"),t.path().join("DISC_002.iso")];
        save(&path,&p).unwrap();
        assert_eq!(load(&path).unwrap().prepared_images,p.prepared_images);
        let mut legacy=serde_json::to_value(&p).unwrap();
        legacy.as_object_mut().unwrap().remove("prepared_images");
        assert!(serde_json::from_value::<Project>(legacy).unwrap().prepared_images.is_empty());
        p.prepared_images.push(p.prepared_images[0].clone());
        assert!(p.validate().is_err());
        p.prepared_images.pop();p.prepared_images.push(PathBuf::from("relative.iso"));
        assert!(p.validate().is_err());
    }
    #[test]fn streamed_revision_preserves_exact_bytes_and_bounded_comparison(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("streamed.json.das");
        let mut p=sample();p.name="Large fixture ".repeat(20_000);
        let expected=serde_json::to_vec_pretty(&p).unwrap();
        let token=save_new_revision(&path,&p).unwrap();
        assert_eq!(token,revision_token(&expected));assert_eq!(std::fs::read(&path).unwrap(),expected);
        assert!(reader_matches(std::io::Cursor::new(&expected),&expected).unwrap());
        assert!(!reader_matches(std::io::Cursor::new(&expected[..expected.len()-1]),&expected).unwrap());
        assert!(!reader_matches(std::io::Cursor::new(&expected),&expected[..expected.len()-1]).unwrap());
        let mut changed=expected.clone();changed[70_000]^=1;
        assert!(!reader_matches(std::io::Cursor::new(&changed),&expected).unwrap());
        let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        p.name.push('x');
        assert!(progress::cancellable(flag,||save_revision(&path,&token,&p)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),expected);
        let next=save_revision(&path,&token,&p).unwrap();
        let updated=serde_json::to_vec_pretty(&p).unwrap();
        assert_eq!(next,revision_token(&updated));assert_eq!(std::fs::read(&path).unwrap(),updated);
    }
    #[test]fn guarded_revision_backup_and_external_edit(){
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("legacy.das.json");
        let mut p=sample();
        let token=save_new_revision(&path,&p).unwrap();
        let original=std::fs::read(&path).unwrap();
        p.name="Updated archive".into();
        let updated=save_revision(&path,&token,&p).unwrap();
        assert_ne!(token,updated);
        assert_eq!(load_revision(&path).unwrap().1,updated);
        assert_eq!(load(&path).unwrap().name,p.name);
        let backups:Vec<_>=std::fs::read_dir(dir.path()).unwrap().map(|e|e.unwrap().path())
            .filter(|p|p.file_name().unwrap().to_string_lossy().starts_with("das-project-backup-")).collect();
        assert_eq!(backups.len(),1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(),original);
        assert_eq!(save_revision(&path,&updated,&p).unwrap(),updated);
        assert!(save_revision(&path,&token,&sample()).is_err());
        let lock=RevisionLock::acquire(&path).unwrap();
        assert!(save_revision(&path,&updated,&sample()).is_err());
        drop(lock);
        let mut changed=std::fs::read(&path).unwrap();changed.push(b'\n');
        std::fs::write(&path,&changed).unwrap();
        assert!(save_revision(&path,&updated,&sample()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),changed);
    }
    #[test]fn revision_blocks_changes_to_locked_or_existing_image_assignments(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("project.json.das");
        let mut p=sample();let rev=save_new_revision(&path,&p).unwrap();
        p.plan.as_mut().unwrap().discs[0].label="CHANGED".into();
        assert!(save_revision(&path,&rev,&p).is_err());
        let mut p=load(&path).unwrap();p.plan.as_mut().unwrap().discs[0].locked=false;
        let rev=save_revision(&path,&rev,&p).unwrap();
        let dir=crate::image::project_image_directory(&path,&p.storage).unwrap();std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("DISC_001.iso"),b"existing").unwrap();
        p.plan.as_mut().unwrap().discs[0].label="CHANGED".into();
        assert!(save_revision(&path,&rev,&p).is_err());
        assert_eq!(load(&path).unwrap().plan.unwrap().discs[0].label,"DISC_001");
    }
    #[test]fn revision_preserves_linked_history(){
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("archive.json.das");
        let jpath=dir.path().join("jobs.sqlite.daj");
        let j=crate::jobs::Journal::create(&jpath).unwrap();
        let mut p=sample();
        p.recording_history=Some(j.snapshot(&jpath).unwrap().link);
        let token=save_new_revision(&path,&p).unwrap();
        p.recording_history=None;
        assert!(save_revision(&path,&token,&p).is_err());
        assert!(load(&path).unwrap().recording_history.is_some());
    }
    #[test]fn preferred_filename_and_legacy_readability(){
        let dir=tempfile::tempdir().unwrap();
        for name in ["archive","archive.json","archive.das","archive.das.json","archive.json.das","archive.JSON.DAS","archive.json.das.das"]{
            assert_eq!(normalized_save_path(&dir.path().join(name)).unwrap(),dir.path().join("archive.json.das"));
        }
        assert_eq!(normalized_save_path(&dir.path().join("archive.v2")).unwrap(),dir.path().join("archive.v2.json.das"));
        let legacy=dir.path().join("legacy.das.json");
        save(&legacy,&sample()).unwrap();
        assert!(load(&legacy).is_ok());
        let preferred=normalized_save_path(&legacy).unwrap();
        save(&preferred,&load(&legacy).unwrap()).unwrap();
        assert!(legacy.exists());
        assert!(save(&preferred,&sample()).is_err());
    }
    #[test]fn storage_roundtrip_and_legacy_default(){
        let dir=tempfile::tempdir().unwrap();
        let mut p=sample();
        p.storage.scratch=Some(dir.path().canonicalize().unwrap());
        p.storage.image_output=Some(dir.path().canonicalize().unwrap());
        let mut json=serde_json::to_value(&p).unwrap();
        let restored:Project=serde_json::from_value(json.clone()).unwrap();
        assert_eq!(restored.storage,p.storage);
        json.as_object_mut().unwrap().remove("storage");
        let old:Project=serde_json::from_value(json).unwrap();
        assert_eq!(old.storage,crate::storage::Settings::default());
    }
    #[test]fn reject_omitted_files_and_unknown_version(){
        let mut p=sample();p.plan.as_mut().unwrap().discs.clear();assert!(p.validate().is_err());
        let mut p=sample();p.version+=1;assert!(p.validate().is_err());
    }
}

#[cfg(test)]
#[test]fn recording_history_link_roundtrip(){
    let t=tempfile::tempdir().unwrap();let journal=t.path().join("archive.sqlite.daj");
    let j=crate::jobs::Journal::create(&journal).unwrap();
    let mut p=Project::default();p.recording_history=Some(j.snapshot(&journal).unwrap().link);
    let file=t.path().join("archive.json.das");save(&file,&p).unwrap();
    assert_eq!(load(&file).unwrap().recording_history,p.recording_history);
    let mut json=serde_json::to_value(&p).unwrap();json.as_object_mut().unwrap().remove("recording_history");
    assert!(serde_json::from_value::<Project>(json).unwrap().recording_history.is_none());
}
