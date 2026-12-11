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
// Preserve the existing path_key comparison semantics, including lossy
// conversion and Unicode case folding, while avoiding owned strings for
// the common ASCII case.
fn same_path_component(a:&std::ffi::OsStr,b:&std::ffi::OsStr)->bool{
    let a=a.to_string_lossy();let b=b.to_string_lossy();
    #[cfg(windows)]{
        if a.is_ascii()&&b.is_ascii(){a.eq_ignore_ascii_case(&b)}else{a.to_lowercase()==b.to_lowercase()}
    }
    #[cfg(not(windows))]{a==b}
}
fn within(path:&Path,root:&Path)->bool{
    let mut parts=path.components();
    for component in root.components(){
        if !parts.next().is_some_and(|p|same_path_component(p.as_os_str(),component.as_os_str())){return false;}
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
/// Indexed evidence review for one saved observation. Keep the single-file
/// path as a reference and independently revalidate batch context at the end.
#[derive(PartialEq,Eq)]
struct ReviewIndex{
    paths:HashMap<String,usize>,
    identities:HashMap<(u64,u64,u128),usize>,
    planned_paths:HashSet<String>,
    planned_ids:HashSet<(u64,u64,u128)>,
    roots:Vec<(bool,Option<PathBuf>)>,
}
fn review_index(p:&crate::project::Project,c:&ConnectionSettings,files:&[MediaFile],sizes:&HashSet<u64>)->Result<ReviewIndex>{
    let mut index=ReviewIndex{paths:HashMap::new(),identities:HashMap::new(),planned_paths:HashSet::new(),planned_ids:HashSet::new(),roots:vec![]};
    for f in files{
        progress::checkpoint()?;
        if let Some(path)=&f.local_path{*index.paths.entry(path_key(path)).or_default()+=1;}
        if sizes.contains(&f.bytes)&&f.state==FileState::Ready{
            if let Ok((path,_))=checked_file(f){if let Ok(Some((volume,id)))=file_identity(&path){*index.identities.entry((f.bytes,volume,id)).or_default()+=1;}}
        }
    }
    if let Some(plan)=&p.plan{
        for entry in plan.discs.iter().flat_map(|d|d.files.iter()).chain(plan.oversized.iter()){
            progress::checkpoint()?;
            index.planned_paths.insert(path_key(&entry.source));
            if let Ok(path)=entry.source.canonicalize(){index.planned_paths.insert(path_key(&path));}
            if sizes.contains(&entry.bytes){if let Ok(Some((volume,id)))=file_identity(&entry.source){index.planned_ids.insert((entry.bytes,volume,id));}}
        }
    }
    index.roots.extend(p.sources.iter().map(|r|(true,r.canonicalize().ok())));
    for other in &p.media_connections{if other!=c{index.roots.extend(other.mappings.iter().map(|m|(false,m.local_root.canonicalize().ok())));}}
    Ok(index)
}
pub(crate) fn inspect_many(project:&Path,revision:&str,c:&ConnectionSettings,observation_id:i64,ids:&[u64],shared:Option<&Path>)->Result<Vec<MatchReport>>{
    if ids.is_empty()||ids.len()>crate::media_append::MAX_BATCH{bail!("Invalid media review batch size");}
    if ids.len()==1{return Ok(vec![inspect(project,revision,c,observation_id,ids[0],shared)?]);}
    let (p,rev)=crate::project::load_revision(project)?;
    if rev!=revision||!p.media_connections.contains(c){bail!("Saved project changed");}
    let view=crate::media_inventory::load(project,revision,c)?;
    if view.stale||view.snapshot_id!=Some(observation_id){bail!("Media observation stale or superseded");}
    let snapshot=view.snapshot.context("No saved media observation")?;
    let by_id:HashMap<_,_>=snapshot.review.files.iter().map(|f|(f.file_id,f)).collect();
    let mut seen=HashSet::new();let mut selected=Vec::new();let mut sizes=HashSet::new();
    for id in ids{
        if !seen.insert(*id){bail!("Repeated media candidate");}
        let f=*by_id.get(id).context("File not in saved observation")?;
        selected.push(f);sizes.insert(f.bytes);
    }
    let evidence=crate::manual_archive::collect_evidence(project)?;
    let shared_before=collect_shared(shared,&evidence.project)?;
    #[cfg(test)] let full_batch=ids.len()==crate::media_append::MAX_BATCH;
    #[cfg(test)] let index_started=std::time::Instant::now();
    let index=review_index(&p,c,&snapshot.review.files,&sizes)?;
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=filesystem_alias_index elapsed_ms={}",index_started.elapsed().as_millis());}
    let mut matches:HashMap<(u64,String),(usize,usize,usize)>=HashMap::new();
    for row in evidence.rows.iter().chain(shared_before.iter().flat_map(|v|v.rows.iter())){
        if let Some(hash)=&row.entry.sha256{
            let count=matches.entry((row.entry.bytes,hash.to_ascii_lowercase())).or_default();
            if row.note.starts_with("Successful full readback in source journal,"){count.0+=1;}else{count.1+=1;}
        }
    }
    for mark in &p.manual_archive{if mark.imported_from.is_some(){if let Some(hash)=&mark.entry.sha256{
        matches.entry((mark.entry.bytes,hash.to_ascii_lowercase())).or_default().2+=1;
    }}}
    let mut reports=Vec::with_capacity(selected.len());let mut stamps=Vec::with_capacity(selected.len());
    let mut checksum_buffer=vec![0u8;1024*1024];
    #[cfg(test)] let hash_started=std::time::Instant::now();
    for (n,f) in selected.iter().enumerate(){
        progress::checkpoint()?;progress::report("Reviewing media evidence batch",n as u64,Some(selected.len() as u64),progress::Unit::Files);
        let (local,stamp)=checked_file(f)?;let identity=file_identity(&local)?;
        let mut report=MatchReport{file_id:f.file_id,sha256:String::new(),confirmed_readbacks:0,owner_declarations:0,imported_declarations:0,
            folder_overlap:false,other_mapping_overlap:false,planned_overlap:index.planned_paths.contains(&path_key(&local)),
            same_snapshot_alias:index.paths.get(&path_key(f.local_path.as_ref().unwrap())).copied().unwrap_or(0)>1,unresolved_roots:0};
        for (folder,root) in &index.roots{
            match root{None=>report.unresolved_roots+=1,Some(root) if within(&local,root)=>{if *folder{report.folder_overlap=true;}else{report.other_mapping_overlap=true;}},_=>{}}
        }
        if let Some((volume,id))=identity{
            report.same_snapshot_alias|=index.identities.get(&(f.bytes,volume,id)).copied().unwrap_or(0)>1;
            report.planned_overlap|=index.planned_ids.contains(&(f.bytes,volume,id));
        }
        let mut done=0u64;
        progress::report("Review selected media checksum",0,Some(f.bytes),progress::Unit::Bytes);
        let hash=digest_counted_buffered(&local,&mut checksum_buffer,|n|{done=done.saturating_add(n);progress::report("Review selected media checksum",done,Some(f.bytes),progress::Unit::Bytes);})?;
        if file_identity(&local)?!=identity||checked_file(f)?!=(local.clone(),stamp){bail!("Mapped source changed during checksum review");}
        let (readbacks,declared,imported)=matches.get(&(f.bytes,hash.to_ascii_lowercase())).copied().unwrap_or_default();
        report.confirmed_readbacks=readbacks;report.owner_declarations=declared;report.imported_declarations=imported;report.sha256=hash;
        stamps.push((local,stamp,identity));reports.push(report);
    }
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=filesystem_hash_and_checks elapsed_ms={}",hash_started.elapsed().as_millis());}
    #[cfg(test)] let recheck_started=std::time::Instant::now();
    if review_index(&p,c,&snapshot.review.files,&sizes)?!=index{bail!("Media alias or source identity changed during batch review");}
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=filesystem_alias_recheck elapsed_ms={}",recheck_started.elapsed().as_millis());}
    #[cfg(test)] let stamps_started=std::time::Instant::now();
    for (f,(path,stamp,identity)) in selected.iter().zip(stamps){
        progress::checkpoint()?;
        if checked_file(f)?!=(path.clone(),stamp)||file_identity(&path)?!=identity{bail!("Mapped source changed during batch review");}
    }
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=filesystem_selected_recheck elapsed_ms={}",stamps_started.elapsed().as_millis());}
    if crate::manual_archive::collect_evidence(project)?!=evidence||collect_shared(shared,&evidence.project)?!=shared_before{bail!("Archive evidence changed during batch review");}
    // The full snapshot and indexes have passed their exact rechecks.
    // Do not retain them while loading the final observation identity.
    drop((selected,by_id,index,matches,sizes,seen));
    drop((snapshot,p,evidence,shared_before));
    let now=crate::media_inventory::load(project,revision,c)?;
    if now.stale||now.snapshot_id!=Some(observation_id){bail!("Media observation changed during batch review");}
    Ok(reports)
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::{media::{Service,Mapping},media_api::{Version,Review},media_inventory as inv};
    #[test]fn reused_checksum_buffer_matches_fresh_digest_across_file_sizes(){
        let t=tempfile::tempdir().unwrap();
        let mut buffer=vec![0xa5;1024*1024];
        for (i,size) in [2_100_123usize,8,0,1_048_577,17].into_iter().enumerate(){
            let path=t.path().join(format!("{i}.bin"));
            std::fs::write(&path,vec![i as u8;size]).unwrap();
            let mut counted=0u64;
            assert_eq!(digest_counted_buffered(&path,&mut buffer,|n|counted+=n).unwrap(),digest(&path).unwrap());
            assert_eq!(counted,size as u64);
        }
    }
    #[test]fn component_comparison_matches_existing_path_keys(){
        for a in ["Media","media","MÉDIA","média","media2","ß","SS"]{
            for b in ["Media","media","MÉDIA","média","media2","ß","SS"]{
                assert_eq!(same_path_component(std::ffi::OsStr::new(a),std::ffi::OsStr::new(b)),path_key(Path::new(a))==path_key(Path::new(b)));
            }
        }
    }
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
