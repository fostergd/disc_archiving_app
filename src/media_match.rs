//! Explicit selected-file evidence review. Never assigns, skips, or archives a file.
use super::*;
use crate::{media::ConnectionSettings,media_api::{MediaFile,FileState},manual_archive::EvidenceSnapshot};
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub struct MatchReport{
    pub file_id:u64,pub sha256:String,pub confirmed_readbacks:usize,pub owner_declarations:usize,
    pub imported_declarations:usize,pub folder_overlap:bool,pub other_mapping_overlap:bool,
    pub planned_overlap:bool,pub same_snapshot_alias:bool,pub unresolved_roots:usize,
}
pub(crate) fn path_key(p:&Path)->String{
    let s=p.to_string_lossy();
    #[cfg(windows)]{s.to_lowercase()}
    #[cfg(not(windows))]{s.into_owned()}
}
/// Identity from an opened regular file, not a path string. Network servers
/// may not supply stable IDs; do not treat a missing ID as proof of distinction.
#[cfg(windows)]
pub(crate) fn file_identity(path:&Path)->Result<Option<(u64,u128)>>{
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]struct Info{volume:u64,id:[u8;16]}
    #[link(name="kernel32")]
    extern "system"{fn GetFileInformationByHandleEx(handle:*mut std::ffi::c_void,class:i32,info:*mut std::ffi::c_void,size:u32)->i32;}
    let file=File::open(path)?;
    let mut info=Info{volume:0,id:[0;16]};
    let ok=unsafe{GetFileInformationByHandleEx(file.as_raw_handle(),18,(&mut info as *mut Info).cast(),std::mem::size_of::<Info>() as u32)};
    if ok==0||info.id==[0;16]{return Ok(None);}
    Ok(Some((info.volume,u128::from_le_bytes(info.id))))
}
#[cfg(unix)]
pub(crate) fn file_identity(path:&Path)->Result<Option<(u64,u128)>>{
    use std::os::unix::fs::MetadataExt;
    let m=std::fs::metadata(path)?;Ok(Some((m.dev(),u128::from(m.ino()))))
}
#[cfg(not(any(windows,unix)))]
pub(crate) fn file_identity(_path:&Path)->Result<Option<(u64,u128)>>{Ok(None)}
fn within(path:&Path,root:&Path)->bool{
    let mut parts=path.components();
    for component in root.components(){
        if !parts.next().is_some_and(|p|path_key(Path::new(p.as_os_str()))==path_key(Path::new(component.as_os_str()))){return false;}
    }
    true
}
pub(crate) fn checked_file(f:&MediaFile)->Result<(PathBuf,std::time::SystemTime)>{
    if f.state!=FileState::Ready{bail!("Selected file was not locally ready in the saved observation");}
    let path=f.local_path.as_ref().context("No mapped local file")?;
    let expected=f.modified.context("No observed local modification timestamp; refresh before checksum review")?;
    let ancestors:Vec<_>=path.ancestors().filter(|p|!p.as_os_str().is_empty()).collect();
    for p in ancestors.into_iter().rev(){
        let m=std::fs::symlink_metadata(p)?;
        if redirected(&m)||(p==path&&!m.is_file())||(p!=path&&!m.is_dir()){bail!("Mapped source is redirected or unsafe");}
        if p==path&&(m.len()!=f.bytes||m.modified()?!=expected){bail!("Mapped file changed since observation; refresh inventory");}
    }
    Ok((path.canonicalize()?,expected))
}
fn matching(e:&Entry,bytes:u64,hash:&str)->bool{
    e.bytes==bytes&&e.sha256.as_ref().is_some_and(|h|h.eq_ignore_ascii_case(hash))
}
fn collect_shared(path:Option<&Path>,project:&Path)->Result<Vec<EvidenceSnapshot>>{
    let mut rows=vec![];
    if let Some(db)=path{
        for cached in crate::shared_history::list(db)?{
            if cached.project==project{continue;}
            let fresh=crate::manual_archive::collect_evidence(&cached.project).context("Registered archive evidence unavailable")?;
            if fresh!=cached{bail!("Registered archive evidence changed; refresh shared history registration first");}
            rows.push(fresh);
        }
    }
    Ok(rows)
}
pub fn inspect(project:&Path,revision:&str,c:&ConnectionSettings,observation_id:i64,file_id:u64,shared:Option<&Path>)->Result<MatchReport>{
    let (p,rev)=crate::project::load_revision(project)?;
    if rev!=revision||!p.media_connections.contains(c){bail!("Saved project changed");}
    let view=crate::media_inventory::load(project,revision,c)?;
    if view.stale||view.snapshot_id!=Some(observation_id){bail!("Media observation is stale or superseded; refresh before checksum review");}
    let snapshot=view.snapshot.context("No saved media observation")?;
    let f=snapshot.review.files.iter().find(|f|f.file_id==file_id).context("File not in saved observation")?;
    let (local,stamp)=checked_file(f)?;
    let evidence=crate::manual_archive::collect_evidence(project)?;
    let shared_before=collect_shared(shared,&evidence.project)?;
    let mut report=MatchReport{file_id,sha256:String::new(),confirmed_readbacks:0,owner_declarations:0,imported_declarations:0,
        folder_overlap:false,other_mapping_overlap:false,planned_overlap:false,same_snapshot_alias:false,unresolved_roots:0};
    // Component comparisons avoid matching /media2 to /media. Canonicalize
    // roots when available; unresolved roots are not evidence of disjointness.
    let mut overlap=|root:&Path|->bool{
        match root.canonicalize(){Ok(root)=>within(&local,&root),Err(_)=>{report.unresolved_roots+=1;false}}
    };
    for root in &p.sources{if overlap(root){report.folder_overlap=true;}}
    for conn in &p.media_connections{if conn!=c{for m in &conn.mappings{if overlap(&m.local_root){report.other_mapping_overlap=true;}}}}
    drop(overlap);
    if let Some(plan)=&p.plan{
        for entry in plan.discs.iter().flat_map(|d|d.files.iter()).chain(plan.oversized.iter()){
            if entry.source==local||entry.source.canonicalize().is_ok_and(|path|path_key(&path)==path_key(&local)){report.planned_overlap=true;}
        }
    }
    // Same mapped path aliases are candidates, not proof that different
    // mapped drives, UNC aliases or hard links represent distinct files.
    for other in &snapshot.review.files{
        if other.file_id!=file_id&&other.local_path.as_ref().is_some_and(|path|path_key(path)==path_key(f.local_path.as_ref().unwrap())){
            report.same_snapshot_alias=true;
        }
    }
    let identity=file_identity(&local)?;
    if let Some(id)=identity{
        for other in &snapshot.review.files{
            if other.file_id!=file_id&&other.bytes==f.bytes&&other.state==FileState::Ready{
                if let Ok((path,_))=checked_file(other){if file_identity(&path).ok().flatten()==Some(id){report.same_snapshot_alias=true;}}
            }
        }
        if let Some(plan)=&p.plan{
            for entry in plan.discs.iter().flat_map(|d|d.files.iter()).chain(plan.oversized.iter()){
                if entry.bytes==f.bytes&&file_identity(&entry.source).ok().flatten()==Some(id){report.planned_overlap=true;}
            }
        }
    }
    let hash=digest_stage(&local,"Review selected media checksum",f.bytes)?;
    if file_identity(&local)?!=identity{bail!("Mapped file identity changed during checksum review");}
    if checked_file(f)?!=(local.clone(),stamp){bail!("Mapped source changed during checksum review");}
    if crate::manual_archive::collect_evidence(project)?!=evidence||collect_shared(shared,&evidence.project)?!=shared_before{bail!("Archive evidence changed during checksum review");}
    for row in evidence.rows.iter().chain(shared_before.iter().flat_map(|v|v.rows.iter())){
        if matching(&row.entry,f.bytes,&hash){
            if row.note.starts_with("Successful full readback in source journal,"){report.confirmed_readbacks+=1;}
            else{report.owner_declarations+=1;}
        }
    }
    for m in &p.manual_archive{if m.imported_from.is_some()&&matching(&m.entry,f.bytes,&hash){report.imported_declarations+=1;}}
    let now=crate::media_inventory::load(project,revision,c)?;
    if now.stale||now.snapshot_id!=Some(observation_id){bail!("Media observation changed during checksum review");}
    report.sha256=hash;Ok(report)
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::{media::{Service,Mapping},media_api::{Version,Review},media_inventory as inv};
    #[test]fn physical_identity_detects_hardlinks_when_available(){
        let t=tempfile::tempdir().unwrap();let a=t.path().join("a.bin");let b=t.path().join("b.bin");let c=t.path().join("c.bin");
        std::fs::write(&a,b"abc").unwrap();std::fs::write(&c,b"abc").unwrap();std::fs::hard_link(&a,&b).unwrap();
        let first=file_identity(&a).unwrap();let alias=file_identity(&b).unwrap();
        assert_eq!(first,alias);
        if let Some(id)=first{assert_ne!(file_identity(&c).unwrap(),Some(id));}
    }
    #[test]fn selected_checksum_matches_declared_content_and_detects_overlap_without_mutating_project(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let old=media.join("old.bin");let copy=media.join("copy.bin");std::fs::write(&old,b"abc").unwrap();std::fs::write(&copy,b"abc").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),
            scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let mut p=crate::project::Project::default();p.sources=vec![media.clone()];p.media_connections=vec![c.clone()];
        p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        let project=root.join("p.json.das");let rev=crate::project::save_new_revision(&project,&p).unwrap();
        let entry=p.inventory.unwrap().files.into_iter().find(|e|e.source==old).unwrap();
        let rev=crate::manual_archive::mark_saved(&project,&rev,&[entry],"External archive").unwrap();
        let before=std::fs::read(&project).unwrap();
        let stamp=std::fs::metadata(&copy).unwrap().modified().unwrap();
        let file=MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:"/tv/copy.bin".into(),
            bytes:3,local_path:Some(copy.clone()),state:FileState::Ready,modified:Some(stamp)};
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![file]}).unwrap();
        let id=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();
        let report=inspect(&project,&rev,&c,id,1,None).unwrap();
        assert_eq!(report.owner_declarations,1);assert_eq!(report.confirmed_readbacks,0);assert!(report.folder_overlap);
        assert_eq!(std::fs::read(&project).unwrap(),before);
        std::fs::write(&copy,b"changed").unwrap();assert!(inspect(&project,&rev,&c,id,1,None).is_err());
        assert!(!within(&root.join("media2/file"),&media));
    }
}
