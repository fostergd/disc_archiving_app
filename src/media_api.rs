//! Explicit GET-only media-manager inventory review. No plan or journal writes.
use super::*;
use crate::media::{ConnectionSettings,Service,Scope};
use serde_json::Value;

const MAX_BODY:usize=32*1024*1024;
const MAX_PARENTS:usize=20_000;
const MAX_FILES:usize=500_000;

/// Secrets are never serializable or printable. Best-effort clearing of the owned buffer.
pub struct ApiKey(Vec<u8>);
impl ApiKey{
    pub fn new(s:&str)->Result<Self>{
        if s.is_empty()||s.len()>256||!s.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'-'||c==b'_'){
            bail!("Invalid API key format");
        }
        Ok(Self(s.as_bytes().to_vec()))
    }
    fn as_str(&self)->&str{std::str::from_utf8(&self.0).expect("validated ASCII key")}
}
impl Drop for ApiKey{fn drop(&mut self){for b in &mut self.0{unsafe{std::ptr::write_volatile(b,0)}}}}

/// A fixed allowlist of API requests: no arbitrary path or write method.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Request{Status,Roots,Parents,Files(u64)}
fn version_path(s:Service)->&'static str{match s{Service::Sonarr|Service::Radarr=>"v3",Service::Lidarr=>"v1"}}
impl Request{
    pub fn path(self,s:Service)->String{
        let prefix=format!("/api/{}",version_path(s));
        match (self,s){
            (Self::Status,_)=>format!("{prefix}/system/status"),
            (Self::Roots,_)=>format!("{prefix}/rootfolder"),
            (Self::Parents,Service::Sonarr)=>format!("{prefix}/series"),
            (Self::Parents,Service::Radarr)=>format!("{prefix}/movie"),
            (Self::Parents,Service::Lidarr)=>format!("{prefix}/artist"),
            (Self::Files(id),Service::Sonarr)=>format!("{prefix}/episodefile?seriesId={id}"),
            (Self::Files(id),Service::Radarr)=>format!("{prefix}/moviefile?movieId={id}"),
            (Self::Files(id),Service::Lidarr)=>format!("{prefix}/trackfile?artistId={id}"),
        }
    }
}
pub trait GetTransport{
    fn get(&mut self,request:Request)->Result<Vec<u8>>;
}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub struct Version{pub application:String,pub version:String,pub api:String}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub enum FileState{Ready,Unmapped,Unavailable,SizeMismatch,Unsafe}
#[derive(Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct MediaFile{
    pub instance:String,pub service:Service,pub parent_id:u64,pub file_id:u64,
    pub remote_path:String,pub bytes:u64,pub local_path:Option<PathBuf>,pub state:FileState,
    #[serde(default)]
    pub modified:Option<std::time::SystemTime>,
}
#[derive(Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Review{pub version:Version,pub files:Vec<MediaFile>}

fn get_json(t:&mut impl GetTransport,r:Request)->Result<Value>{
    progress::checkpoint()?;
    let response=t.get(r);
    // Preserve cancellation rather than rewriting it as a connection failure.
    progress::checkpoint()?;
    let b=response.map_err(|_|anyhow::anyhow!("Media API request failed; review connection, authorization and server availability"))?;
    if b.len()>MAX_BODY{bail!("Media API response exceeded size limit");}
    serde_json::from_slice(&b).map_err(|_|anyhow::anyhow!("Invalid media API JSON response"))
}
fn positive(v:&Value,key:&str)->Result<u64>{v.get(key).and_then(Value::as_u64).filter(|n|*n>0).context("Missing or invalid media API ID")}
fn text<'a>(v:&'a Value,key:&str)->Result<&'a str>{v.get(key).and_then(Value::as_str).filter(|s|!s.is_empty()).context("Missing media API field")}
pub fn detect(c:&ConnectionSettings,t:&mut impl GetTransport)->Result<Version>{
    c.validate()?;
    let v=get_json(t,Request::Status)?;
    if !text(&v,"appName")?.eq_ignore_ascii_case(c.service.label()){bail!("Connected service does not match configured service");}
    let ver=text(&v,"version")?;
    if ver.len()>64||!ver.bytes().all(|b|b.is_ascii_alphanumeric()||b".-+".contains(&b)){bail!("Invalid application version");}
    let major=ver.split('.').next().and_then(|s|s.parse::<u32>().ok()).context("Invalid application version")?;
    let supported=match c.service{Service::Sonarr=>matches!(major,3|4),Service::Radarr=>matches!(major,3..=6),Service::Lidarr=>matches!(major,1..=3)};
    if !supported{bail!("Application major version not yet supported");}
    Ok(Version{application:c.service.label().into(),version:ver.into(),api:version_path(c.service).into()})
}
#[derive(Clone,Debug)]
pub struct LibraryItem{pub id:u64,pub path:Option<String>,pub title:String}
#[derive(Clone,Debug)]
pub struct LibraryDiscovery{pub version:Version,pub roots:Vec<String>,pub parents:Vec<LibraryItem>}
fn roots(t:&mut impl GetTransport)->Result<Vec<String>>{
    let raw=get_json(t,Request::Roots)?;let rows=raw.as_array().context("Expected root-folder array")?;
    if rows.len()>4096{bail!("Root list exceeds limit");}
    let mut result:Vec<String>=vec![];
    for row in rows{
        progress::checkpoint()?;let path=text(row,"path")?;
        crate::media::path_within(path,path)?;
        if result.iter().any(|p|crate::media::same_root(p,path).unwrap_or(false)){bail!("Duplicate root path");}
        result.push(path.into());
    }
    Ok(result)
}
pub fn discover_library(c:&ConnectionSettings,t:&mut impl GetTransport)->Result<LibraryDiscovery>{
    let version=detect(c,t)?;let roots=roots(t)?;let raw=get_json(t,Request::Parents)?;
    let rows=raw.as_array().context("Expected media library array")?;
    if rows.len()>MAX_PARENTS{bail!("Media library exceeds review limit");}
    let mut ids=HashSet::new();let mut parents=vec![];
    for p in rows{
        progress::checkpoint()?;let id=positive(p,"id")?;if !ids.insert(id){bail!("Duplicate media library ID");}
        let title=p.get("title").or_else(||p.get("artistName")).and_then(Value::as_str).unwrap_or("").chars().take(256).collect();
        let path=p.get("path").and_then(Value::as_str).map(str::to_owned);
        parents.push(LibraryItem{id,path,title});
    }
    Ok(LibraryDiscovery{version,roots,parents})
}
fn mapped(c:&ConnectionSettings,path:&str,bytes:u64)->Result<(Option<PathBuf>,FileState,Option<std::time::SystemTime>)>{
    let Ok(local)=c.map_path_validated(path) else{return Ok((None,FileState::Unmapped,None));};
    let mut modified=None;
    // Check every existing ancestor for redirects; never follow a junction/symlink
    // into another tree. No payload reads or hashes in inventory discovery.
    let ancestors:Vec<_>=local.ancestors().filter(|p|!p.as_os_str().is_empty()).collect();
    for p in ancestors.into_iter().rev(){
        let m=match progress::io_boundary(||std::fs::symlink_metadata(p))?{
            Ok(m)=>m,
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
                // Windows network failures are not evidence that a media file vanished.
                #[cfg(windows)]
                if transient_network(&e){return Err(anyhow::Error::new(e).context("Network storage unavailable; retain previous observation"));}
                return Ok((Some(local.clone()),FileState::Unavailable,None));
            }
            Err(e)=>{let detail=format!("Mapped path metadata failed ({:?}, OS error {:?}); retain previous observation",e.kind(),e.raw_os_error());return Err(anyhow::Error::new(e).context(detail));},
        };
        if redirected(&m){return Ok((Some(local.clone()),FileState::Unsafe,None));}
        if p==local{
            if !m.is_file(){return Ok((Some(local.clone()),FileState::Unsafe,None));}
            modified=m.modified().ok();
            if m.len()!=bytes{return Ok((Some(local.clone()),FileState::SizeMismatch,modified));}
        }else if !m.is_dir(){return Ok((Some(local.clone()),FileState::Unsafe,None));}
    }
    Ok((Some(local),FileState::Ready,modified))
}
fn transient_network(e:&std::io::Error)->bool{
    matches!(e.kind(),std::io::ErrorKind::TimedOut|std::io::ErrorKind::Interrupted|std::io::ErrorKind::ConnectionReset|std::io::ErrorKind::ConnectionAborted|std::io::ErrorKind::NotConnected)
    ||matches!(e.raw_os_error(),Some(53|54|59|64|67|121|1203|1222|1231|1232|1236|2250))
}
/// A cumulative retry budget for one mapped root, not a fresh budget per file.
fn retry_transient<T>(remaining:&mut std::time::Duration,operation:impl FnMut()->Result<T>)->Result<T>{
    retry_transient_with(remaining,operation,std::time::Instant::now,std::thread::sleep)
}
// Inject time/wait for deterministic budget tests. Only failed initial calls
// and recovery attempts consume the shared recovery allowance, not ordinary
// successful probes. An in-flight native call cannot be forcibly interrupted.
fn retry_transient_with<T>(remaining:&mut std::time::Duration,mut operation:impl FnMut()->Result<T>,mut now:impl FnMut()->std::time::Instant,mut wait:impl FnMut(std::time::Duration))->Result<T>{
    let mut recovering=false;
    loop{
        progress::checkpoint()?;
        let start=now();
        let result=operation();
        if recovering||result.is_err(){*remaining=remaining.saturating_sub(now().saturating_duration_since(start));}
        progress::checkpoint()?;
        match result{
            Ok(v)=>return Ok(v),
            Err(e)=>{
                if !e.downcast_ref::<std::io::Error>().is_some_and(transient_network)||remaining.is_zero(){return Err(e);}
                progress::stage("Recovering mapped network storage");
                // Leave part of a small remaining budget for the next attempt.
                let delay=std::time::Duration::from_millis(500).min(*remaining/2);
                if delay.is_zero(){return Err(e);}
                let before=now();
                wait(delay);
                *remaining=remaining.saturating_sub(now().saturating_duration_since(before));
                progress::checkpoint()?;
                if remaining.is_zero(){return Err(e);}
                recovering=true;
            }
        }
    }
}
/// Identify network-backed paths; mapped drives may be disconnected.
/// The retry budget bounds sleeps and new attempts; native filesystem calls
/// can themselves block beyond it. No detached filesystem workers are created.
#[cfg(windows)]
fn network_root(path:&Path)->bool{
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component,Prefix};
    #[link(name="kernel32")]
    extern "system"{fn GetDriveTypeW(root:*const u16)->u32;}
    match path.components().next(){
        Some(Component::Prefix(p))=>match p.kind(){
            Prefix::UNC(..)|Prefix::VerbatimUNC(..)=>true,
            Prefix::Disk(letter)|Prefix::VerbatimDisk(letter)=>{
                let root=PathBuf::from(format!("{}:\\",letter as char));
                let wide:Vec<u16>=root.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                // DRIVE_REMOTE or DRIVE_NO_ROOT_DIR: a disconnected drive can report the latter.
                matches!(unsafe{GetDriveTypeW(wide.as_ptr())},1|4)
            },
            _=>false
        },
        _=>false
    }
}
#[cfg(windows)]
fn root_metadata(path:&Path)->Result<()>{
    match progress::io_boundary(||std::fs::symlink_metadata(path))?{
        Ok(m) if m.is_dir()&&!redirected(&m)=>Ok(()),
        Ok(_)=>bail!("Mapped network root is not a regular directory"),
        Err(e)=>{let detail=format!("Mapped network root inaccessible ({:?}, OS error {:?}); retain previous observation",e.kind(),e.raw_os_error());Err(anyhow::Error::new(e).context(detail))}
    }
}
/// Only existing file resources, not wanted episodes, queue or download records.
/// Partial failures return no snapshot: callers must retain previous inventory.
pub fn inventory(c:&ConnectionSettings,t:&mut impl GetTransport)->Result<Review>{
    inventory_with_retry(c,t,30)
}
pub(crate) fn inventory_with_retry(c:&ConnectionSettings,t:&mut impl GetTransport,retry_seconds:u16)->Result<Review>{
    enumerate_files(c,t,retry_seconds,true)
}
/// API-only browse. No mapped storage access, observation writes or archive evidence.
pub fn browse_files(c:&ConnectionSettings,t:&mut impl GetTransport)->Result<Vec<String>>{
    Ok(browse_parent_files(c,t)?.into_iter().map(|(_,path)|path).collect())
}
/// Preserve API parent ownership for hierarchical display; no filesystem probing.
pub fn browse_parent_files(c:&ConnectionSettings,t:&mut impl GetTransport)->Result<Vec<(u64,String)>>{
    Ok(enumerate_files(c,t,0,false)?.files.into_iter().map(|f|(f.parent_id,f.remote_path)).collect())
}
/// Metadata-only comparison of two explicit scopes on the same provider.
/// Sequential API reads are not an atomic snapshot or proof of semantic equivalence.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ScopeComparison{
    pub original:usize,pub replacement:usize,pub unchanged:usize,
    pub added:usize,pub removed:usize,pub changed:usize,pub samples:Vec<String>,
}
pub fn compare_scope_metadata(original:&ConnectionSettings,replacement:&ConnectionSettings,t:&mut impl GetTransport)->Result<ScopeComparison>{
    original.validate()?;replacement.validate()?;
    if original.instance!=replacement.instance||original.service!=replacement.service||
        original.base_url!=replacement.base_url||original.mappings!=replacement.mappings{
        bail!("Scope comparison requires the same exact provider identity and mappings");
    }
    progress::checkpoint()?;
    let before=enumerate_files(original,t,0,false)?;
    let mut result=ScopeComparison{original:before.files.len(),replacement:0,unchanged:0,added:0,removed:0,changed:0,samples:vec![]};
    // Move paths out of the first read; no duplicate full review is retained.
    let mut remaining=std::collections::BTreeMap::new();
    for f in before.files{progress::checkpoint()?;remaining.insert(f.file_id,(f.parent_id,f.remote_path,f.bytes));}
    let after=enumerate_files(replacement,t,0,false)?;
    if before.version!=after.version{bail!("Provider version changed between metadata reads; compare again");}
    result.replacement=after.files.len();
    for f in after.files{
        progress::checkpoint()?;
        let sample=match remaining.remove(&f.file_id){
            Some((parent,path,bytes)) if parent==f.parent_id&&path==f.remote_path&&bytes==f.bytes=>{result.unchanged+=1;None},
            Some((parent,path,bytes))=>{result.changed+=1;if result.samples.len()<20{Some(format!("Changed ID {}: parent {} | {} | {} bytes -> parent {} | {} | {} bytes",f.file_id,parent,path,bytes,f.parent_id,f.remote_path,f.bytes))}else{None}},
            None=>{result.added+=1;if result.samples.len()<20{Some(format!("Added ID {}: parent {} | {} | {} bytes",f.file_id,f.parent_id,f.remote_path,f.bytes))}else{None}},
        };
        if let Some(s)=sample{result.samples.push(s);}
    }
    result.removed=remaining.len();
    for (id,(parent,path,bytes)) in remaining.into_iter().take(20-result.samples.len()){
        progress::checkpoint()?;result.samples.push(format!("Removed ID {id}: parent {parent} | {path} | {bytes} bytes"));
    }
    progress::checkpoint()?;
    Ok(result)
}
fn enumerate_files(c:&ConnectionSettings,t:&mut impl GetTransport,retry_seconds:u16,check_storage:bool)->Result<Review>{
    if retry_seconds>120{bail!("Network retry budget must be 0 to 120 seconds");}
    let version=detect(c,t)?;
    let selected_roots=match &c.scope{Scope::All|Scope::Hierarchy(_)=>&[][..],Scope::Selected{roots,..}|Scope::Paths{roots,..}|Scope::PathRules{roots,..}=>roots.as_slice()};
    if let Scope::Hierarchy(rules)=&c.scope{
        if !rules.roots.is_empty(){
            let advertised=roots(t)?;
            for root in rules.roots.keys(){if !advertised.iter().any(|p|crate::media::same_root(p,root).unwrap_or(false)){bail!("Hierarchical root no longer advertised; retain previous observation");}}
        }
    }
    if !selected_roots.is_empty(){
        let advertised=roots(t)?;
        for root in selected_roots{
            if !advertised.iter().any(|p|crate::media::same_root(p,root).unwrap_or(false)){bail!("Selected root no longer advertised; retain previous observation");}
        }
    }
    let parents=get_json(t,Request::Parents)?;
    let parents=parents.as_array().context("Expected media library array")?;
    if parents.len()>MAX_PARENTS{bail!("Media library exceeds review limit");}
    let mut seen_parents=HashSet::new();let mut selected=vec![];
    let requested:HashSet<u64>=match &c.scope{Scope::All|Scope::Hierarchy(_)=>HashSet::new(),Scope::Selected{parent_ids,..}|Scope::Paths{parent_ids,..}|Scope::PathRules{parent_ids,..}=>parent_ids.iter().copied().collect()};
    for p in parents{progress::checkpoint()?;
        let id=positive(p,"id")?;
        if !seen_parents.insert(id){bail!("Duplicate media library ID");}
        if !requested.is_empty()&&!requested.contains(&id){continue;}
        if !selected_roots.is_empty(){
            let path=text(p,"path")?;let mut included=false;
            for root in selected_roots{if crate::media::path_within(path,root)?{included=true;break;}}
            if !included{
                if requested.contains(&id){bail!("Selected library moved outside selected roots; retain previous observation");}
                continue;
            }
        }
        if let Scope::Hierarchy(rules)=&c.scope{if !rules.may_select_parent(id){continue;}}
        selected.push((id,p));
    }
    if !requested.is_subset(&seen_parents){bail!("Selected library ID no longer present; retain previous observation");}
    if let Scope::Hierarchy(rules)=&c.scope{
        if rules.parents.keys().chain(rules.paths.keys()).any(|id|!seen_parents.contains(id)){bail!("Hierarchical library ID no longer present; retain previous observation");}
    }
    #[cfg(windows)] let mut checked_roots:HashMap<PathBuf,Option<std::time::Duration>>=HashMap::new();
    let mut seen_files=HashSet::new();let mut files=vec![];let mut fetched_rows=0usize;let total=selected.len() as u64;
    for (index,(id,p)) in selected.into_iter().enumerate(){progress::checkpoint()?;
        progress::report(if check_storage{"Reviewing selected media libraries (count = libraries)"}else{"Browsing media file paths (count = libraries)"},index as u64,Some(total),progress::Unit::Files);
        let rows=get_json(t,Request::Files(id))?;
        let rows=rows.as_array().context("Expected media file array")?;
        if rows.len()>MAX_FILES-fetched_rows{bail!("Media file inventory exceeds review limit");}fetched_rows+=rows.len();
        for f in rows{progress::checkpoint()?;
            let file_id=positive(f,"id")?;
            if !seen_files.insert(file_id){bail!("Duplicate media file ID");}
            let owner=match c.service{Service::Sonarr=>"seriesId",Service::Radarr=>"movieId",Service::Lidarr=>"artistId"};
            if f.get(owner).is_some_and(|v|!v.is_null()&&v.as_u64()!=Some(id)){bail!("Media file parent ID mismatch");}
            let bytes=f.get("size").and_then(Value::as_u64).context("Missing media file size")?;
            // Sonarr/Radarr may expose only relativePath; Lidarr normally
            // provides an absolute path. Never resolve against process CWD.
            let path=match f.get("path").and_then(Value::as_str).filter(|v|!v.is_empty()){
                Some(path)=>path.to_owned(),
                None=>crate::media::relative_file_path(text(p,"path")?,text(f,"relativePath")?)?,
            };
            if !c.allows_parent_file(id,&path)?{bail!("Media file outside selected scope; retain previous observation");}
            if !c.allows_file(id,&path)?{continue;}
            let (local_path,state,modified)=if check_storage{
                #[cfg(windows)]
                {
                    let root=c.map_path_and_root_validated(&path).ok().map(|(_,root)|root.to_owned());
                    if let Some(root)=root{
                        if !checked_roots.contains_key(&root){
                            let budget=if network_root(&root){let mut budget=std::time::Duration::from_secs(retry_seconds.into());retry_transient(&mut budget,||root_metadata(&root))?;Some(budget)}else{None};
                            checked_roots.insert(root.clone(),budget);
                        }
                        if let Some(budget)=checked_roots.get_mut(&root).and_then(Option::as_mut){
                            retry_transient(budget,||{
                                let result=mapped(c,&path,bytes)?;
                                if result.1==FileState::Unavailable{root_metadata(&root)?;}
                                Ok(result)
                            })?
                        }else{mapped(c,&path,bytes)?}
                    }else{mapped(c,&path,bytes)?}
                }
                #[cfg(not(windows))]
                {mapped(c,&path,bytes)?}
            }else{(None,FileState::Unmapped,None)};
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:id,file_id,remote_path:path,bytes,local_path,state,modified});
        }
    }
    // A last-file failure or cancellation must not turn into a completed
    // observation. Recheck every network root actually used by this review.
    #[cfg(windows)]
    if check_storage{
        for (root,budget) in &mut checked_roots{
            if let Some(budget)=budget{retry_transient(budget,||root_metadata(root))?;}
        }
    }
    progress::checkpoint()?;
    progress::report(if check_storage{"Reviewing selected media libraries (count = libraries)"}else{"Browsing media file paths (count = libraries)"},total,Some(total),progress::Unit::Files);
    progress::checkpoint()?;
    Ok(Review{version,files})
}

#[cfg(windows)]
#[path="media_windows.rs"]
mod native;
#[cfg(windows)]
pub use native::{store_key,load_key,delete_key,delete_retained_key,cleanup_interrupted_credential_metadata,review_credential,CredentialReview,identify_retained_key,credential_inventory,CredentialInventory,prompt_and_store_key,WindowsGet,encrypt_machine_key,decrypt_machine_key};

#[cfg(test)]
mod tests{
    use super::*;
    use crate::media::Mapping;
    use serde_json::json;
    struct Mock{items:std::collections::VecDeque<(Request,Value)>}
    impl GetTransport for Mock{
        fn get(&mut self,r:Request)->Result<Vec<u8>>{
            let (expected,v)=self.items.pop_front().context("Unexpected request")?;
            assert_eq!(r,expected);Ok(serde_json::to_vec(&v)?)
        }
    }
    fn config(s:Service,root:&Path)->ConnectionSettings{
        ConnectionSettings{instance:"synthetic".into(),service:s,base_url:"https://example.invalid/arr".into(),
            scope:Scope::All,mappings:vec![Mapping{remote_root:"/library".into(),local_root:root.into()}]}
    }
    #[test]fn legacy_root_intersection_comparison_reports_exact_metadata_changes(){
        let t=tempfile::tempdir().unwrap();
        let mut original=config(Service::Sonarr,&t.path().join("not-present"));
        original.scope=Scope::Selected{roots:vec!["/library".into()],parent_ids:vec![7]};
        let mut replacement=original.clone();
        let mut rules=crate::media::HierarchyRules::new(false);rules.set_parent(7,None,true);rules.set_parent(8,None,true);
        replacement.scope=rules.scope();
        let status=json!({"appName":"Sonarr","version":"4.0.0"});
        let parents=json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/other/show"}]);
        let mut mock=Mock{items:vec![
            (Request::Status,status.clone()),(Request::Roots,json!([{"path":"/library"}])),(Request::Parents,parents.clone()),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/one.bin","size":3},{"id":2,"path":"/library/show/two.bin","size":3},{"id":3,"path":"/library/show/three.bin","size":3}])),
            (Request::Status,status.clone()),(Request::Parents,parents),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/one.bin","size":3},{"id":3,"path":"/other/moved.bin","size":4}])),
            (Request::Files(8),json!([{"id":4,"path":"/other/show/new.bin","size":3}]))
        ].into()};
        let comparison=compare_scope_metadata(&original,&replacement,&mut mock).unwrap();
        assert_eq!((comparison.original,comparison.replacement,comparison.unchanged,comparison.added,comparison.removed,comparison.changed),(3,3,1,1,1,1));
        assert_eq!(comparison.samples.len(),3);assert!(mock.items.is_empty());
        // The old scope must fail closed if its requested parent moved.
        let mut moved=Mock{items:vec![(Request::Status,status),(Request::Roots,json!([{"path":"/library"}])),(Request::Parents,json!([{"id":7,"path":"/other/show"}]))].into()};
        assert!(compare_scope_metadata(&original,&replacement,&mut moved).is_err());assert!(moved.items.is_empty());
        replacement.base_url="https://different.invalid".into();
        let mut empty=Mock{items:Default::default()};
        assert!(compare_scope_metadata(&original,&replacement,&mut empty).is_err());
    }
    #[test]fn transport_cancellation_is_not_reported_as_connection_failure(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        struct Cancel(Arc<AtomicBool>);
        impl GetTransport for Cancel{
            fn get(&mut self,_:Request)->Result<Vec<u8>>{self.0.store(true,Ordering::Relaxed);bail!("transport stopped")}
        }
        let flag=Arc::new(AtomicBool::new(false));
        let mut transport=Cancel(flag.clone());
        let error=progress::cancellable(flag,||get_json(&mut transport,Request::Status)).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }
    #[test]fn parent_only_legacy_conversion_retains_api_selection_and_missing_id_refusal(){
        let t=tempfile::tempdir().unwrap();
        let mut c=config(Service::Sonarr,t.path());
        let legacy=Scope::Selected{roots:vec![],parent_ids:vec![7]};
        c.scope=legacy.clone();
        let converted=crate::media::HierarchyRules::from_legacy_parent_ids(&legacy).unwrap();
        assert!(!converted.matches_scope(&legacy));assert!(converted.matches_scope(&converted.scope()));
        let fixture=||Mock{items:vec![
            (Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),
            (Request::Parents,json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/library/other"}])),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/season1/one.bin","size":3},{"id":2,"path":"/other/moved.bin","size":3}]))
        ].into()};
        let mut old=fixture();let before=browse_parent_files(&c,&mut old).unwrap();assert!(old.items.is_empty());
        c.scope=converted.scope();
        let mut new=fixture();assert_eq!(browse_parent_files(&c,&mut new).unwrap(),before);assert!(new.items.is_empty());
        for scope in [legacy,c.scope.clone()]{
            c.scope=scope;
            let mut missing=Mock{items:vec![(Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),(Request::Parents,json!([{"id":8,"path":"/library/other"}]))].into()};
            assert!(browse_parent_files(&c,&mut missing).is_err());assert!(missing.items.is_empty());
        }
        assert!(crate::media::HierarchyRules::from_legacy_parent_ids(&Scope::Selected{roots:vec!["/library".into()],parent_ids:vec![7]}).is_none());
        assert!(crate::media::HierarchyRules::from_legacy_parent_ids(&Scope::Paths{roots:vec![],parent_ids:vec![7],paths:vec!["/library".into()]}).is_none());
        assert!(crate::media::HierarchyRules::from_legacy_parent_ids(&Scope::Selected{roots:vec![],parent_ids:vec![7,7]}).is_none());
    }
    #[test]fn parent_bound_path_conversion_preserves_reinclusion_and_api_selection(){
        let t=tempfile::tempdir().unwrap();
        let mut c=config(Service::Sonarr,t.path());
        let paths=vec!["/library/show".into(),"/library/show/season1/special.bin".into()];
        let legacy=Scope::PathRules{roots:vec![],parent_ids:vec![7],paths:paths.clone(),excluded:vec!["/library/show/season1".into()]};
        c.scope=legacy.clone();
        let converted=crate::media::HierarchyRules::from_legacy_parent_paths(&c).unwrap();
        let fixture=||Mock{items:vec![
            (Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),
            (Request::Parents,json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/library/other"}])),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/season1/no.bin","size":3},{"id":2,"path":"/library/show/season1/special.bin","size":3},{"id":3,"path":"/library/show/season2/yes.bin","size":3},{"id":4,"path":"/other/moved.bin","size":3}]))
        ].into()};
        let mut old=fixture();let before=browse_parent_files(&c,&mut old).unwrap();assert!(old.items.is_empty());assert_eq!(before.len(),2);
        c.scope=converted.scope();let mut new=fixture();assert_eq!(browse_parent_files(&c,&mut new).unwrap(),before);assert!(new.items.is_empty());
        for scope in [legacy,c.scope.clone()]{
            c.scope=scope;
            let mut missing=Mock{items:vec![(Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),(Request::Parents,json!([{"id":8,"path":"/library/other"}]))].into()};
            assert!(browse_parent_files(&c,&mut missing).is_err());assert!(missing.items.is_empty());
        }
        c.scope=Scope::Paths{roots:vec![],parent_ids:vec![7],paths:paths.clone()};
        let converted=crate::media::HierarchyRules::from_legacy_parent_paths(&c).unwrap();
        let before=browse_parent_files(&c,&mut fixture()).unwrap();c.scope=converted.scope();assert_eq!(browse_parent_files(&c,&mut fixture()).unwrap(),before);
        c.scope=Scope::Paths{roots:vec!["/library".into()],parent_ids:vec![7],paths:paths.clone()};assert!(crate::media::HierarchyRules::from_legacy_parent_paths(&c).is_none());
        c.scope=Scope::Paths{roots:vec![],parent_ids:(1..=20_000).collect(),paths};assert!(crate::media::HierarchyRules::from_legacy_parent_paths(&c).is_none());
    }
    #[test]fn path_scope_filters_existing_files_without_requesting_other_parents(){
        let t=tempfile::tempdir().unwrap();
        let mut c=config(Service::Sonarr,t.path());
        c.scope=Scope::Paths{roots:vec!["/library".into()],parent_ids:vec![7],paths:vec!["/library/show/season1".into()]};
        let mut mock=Mock{items:vec![
            (Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),
            (Request::Roots,json!([{"path":"/library"}])),
            (Request::Parents,json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/library/other"}])),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/season1/one.bin","size":3},{"id":2,"path":"/library/show/season10/two.bin","size":3}]))
        ].into()};
        let view=inventory(&c,&mut mock).unwrap();
        assert_eq!(view.files.len(),1);assert_eq!(view.files[0].file_id,1);assert!(mock.items.is_empty());
    }
    #[test]fn browse_does_not_touch_storage_and_rules_filter_only_review(){
        let t=tempfile::tempdir().unwrap();
        let mut c=config(Service::Sonarr,&t.path().join("not-present"));
        c.scope=Scope::PathRules{roots:vec!["/library".into()],parent_ids:vec![7],paths:vec!["/library/show".into(),"/library/show/season1/special.bin".into()],excluded:vec!["/library/show/season1".into()]};
        let fixture=||Mock{items:vec![
            (Request::Status,json!({"appName":"Sonarr","version":"4.0.0"})),
            (Request::Roots,json!([{"path":"/library"}])),
            (Request::Parents,json!([{"id":7,"path":"/library/show"}])),
            (Request::Files(7),json!([{"id":1,"path":"/library/show/season1/no.bin","size":3},{"id":2,"path":"/library/show/season1/special.bin","size":3},{"id":3,"path":"/library/show/season10/yes.bin","size":3}]))
        ].into()};
        let mut mock=fixture();
        assert_eq!(browse_files(&c,&mut mock).unwrap(),vec!["/library/show/season1/special.bin","/library/show/season10/yes.bin"]);
        assert!(mock.items.is_empty());
        c.scope=Scope::Selected{roots:vec!["/library".into()],parent_ids:vec![7]};
        assert_eq!(browse_files(&c,&mut fixture()).unwrap().len(),3);
    }
    #[test]fn maximum_scope_membership_has_bounded_lookup_work(){
        let t=tempfile::tempdir().unwrap();let mut c=config(Service::Sonarr,t.path());
        c.scope=Scope::Selected{roots:vec!["/library".into()],parent_ids:(1..=20_000).collect()};c.validate().unwrap();
        let start=std::time::Instant::now();
        let mut count=0;
        for id in 1..=100_000{if c.allows_file(id%25_000+1,"/library/file.bin").unwrap(){count+=1;}}
        assert_eq!(count,80_000);
        println!("SCOPE_LOOKUP_MEASUREMENT rows=100000 selected_ids=20000 matches={} elapsed_ms={}",count,start.elapsed().as_millis());
    }
    #[test]fn scoped_inventory_requests_only_selected_parents_and_refuses_drift(){
        let t=tempfile::tempdir().unwrap();let local=t.path().canonicalize().unwrap();
        std::fs::write(local.join("ready.bin"),b"abc").unwrap();
        for (s,v) in [(Service::Sonarr,"4.0.0"),(Service::Radarr,"6.0.0"),(Service::Lidarr,"3.0.0")]{
            let mut c=config(s,&local);c.scope=Scope::Selected{roots:vec!["/library".into()],parent_ids:vec![7]};
            let status=(Request::Status,json!({"appName":s.label(),"version":v}));
            let advertised=(Request::Roots,json!([{"path":"/library"},{"path":"/library2"}]));
            let parents=(Request::Parents,json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/library2/show"},{"id":9,"path":"/library/other"}]));
            let mut mock=Mock{items:vec![status.clone(),advertised.clone(),parents.clone(),(Request::Files(7),json!([{"id":1,"path":"/library/ready.bin","size":3}]))].into()};
            assert_eq!(inventory(&c,&mut mock).unwrap().files.len(),1);assert!(mock.items.is_empty());
            let mut mock=Mock{items:vec![status.clone(),advertised.clone(),parents.clone(),(Request::Files(7),json!([{"id":1,"path":"/library2/ready.bin","size":3}]))].into()};
            assert!(inventory(&c,&mut mock).is_err());
            let mut mock=Mock{items:vec![status.clone(),advertised.clone(),(Request::Parents,json!([{"id":8,"path":"/library2/show"}]))].into()};
            assert!(inventory(&c,&mut mock).is_err());assert!(mock.items.is_empty());
            let mut mock=Mock{items:vec![status.clone(),(Request::Roots,json!([{"path":"/library2"}]))].into()};
            assert!(inventory(&c,&mut mock).is_err());
            let mut mock=Mock{items:vec![status,advertised,parents].into()};
            let discovery=discover_library(&c,&mut mock).unwrap();assert_eq!(discovery.roots.len(),2);assert_eq!(discovery.parents.len(),3);
            let status=(Request::Status,json!({"appName":s.label(),"version":v}));
            c.scope=Scope::Selected{roots:vec![],parent_ids:vec![9]};
            let mut mock=Mock{items:vec![status.clone(),(Request::Parents,json!([{"id":7},{"id":9}])),(Request::Files(9),json!([]))].into()};
            assert!(inventory(&c,&mut mock).unwrap().files.is_empty());assert!(mock.items.is_empty());
            c.scope=Scope::Selected{roots:vec!["/library".into()],parent_ids:vec![]};
            let mut mock=Mock{items:vec![status,(Request::Roots,json!([{"path":"/library"}])),(Request::Parents,json!([{"id":7,"path":"/library/show"},{"id":8,"path":"/library2/show"}])),(Request::Files(7),json!([]))].into()};
            assert!(inventory(&c,&mut mock).unwrap().files.is_empty());assert!(mock.items.is_empty());
        }
    }
    #[test]fn all_services_use_expected_get_endpoints_and_classify_local_files(){
        let t=tempfile::tempdir().unwrap();
        // On Windows the volume root is not a reparse point in the CI fixture.
        let root=t.path().canonicalize().unwrap();
        std::fs::write(root.join("ready.bin"),b"abc").unwrap();
        for (s,v,endpoint) in [(Service::Sonarr,"4.0.0","/api/v3/episodefile?seriesId=7"),
            (Service::Radarr,"6.0.0","/api/v3/moviefile?movieId=7"),(Service::Lidarr,"3.0.0","/api/v1/trackfile?artistId=7")]{
            let c=config(s,&root);
            assert_eq!(Request::Files(7).path(s),endpoint);
            let mut mock=Mock{items:vec![
                (Request::Status,json!({"appName":s.label(),"version":v})),
                (Request::Parents,json!([{"id":7}])),
                (Request::Files(7),json!([
                    {"id":1,"path":"/library/ready.bin","size":3},
                    {"id":2,"path":"/library/ready.bin","size":4},
                    {"id":3,"path":"/library/missing.bin","size":3},
                    {"id":4,"path":"/elsewhere/other.bin","size":3},
                    {"id":5,"path":"/library/../escape.bin","size":3}
                ]))
            ].into()};
            let result=inventory(&c,&mut mock).unwrap();
            assert_eq!(result.files.iter().map(|f|f.state).collect::<Vec<_>>(),
                [FileState::Ready,FileState::SizeMismatch,FileState::Unavailable,FileState::Unmapped,FileState::Unmapped]);
            assert_eq!(result.files[0].parent_id,7);assert_eq!(result.files[0].file_id,1);
            assert!(mock.items.is_empty());
        }
    }
    #[test]fn relative_file_paths_require_safe_absolute_parent(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("Show")).unwrap();std::fs::write(root.join("Show/episode.bin"),b"abc").unwrap();
        let c=config(Service::Sonarr,&root);
        for rel in ["episode.bin","../escape.bin","/absolute.bin","C:/escape.bin","CON.bin","a//b"]{
            let mut mock=Mock{items:vec![
                (Request::Status,json!({"appName":"Sonarr","version":"4.0"})),
                (Request::Parents,json!([{"id":7,"path":"/library/Show"}])),
                (Request::Files(7),json!([{"id":1,"relativePath":rel,"size":3}]))
            ].into()};
            let result=inventory(&c,&mut mock);
            if rel=="episode.bin"{let result=result.unwrap();assert_eq!(result.files[0].state,FileState::Ready);assert_eq!(result.files[0].remote_path,"/library/Show/episode.bin");}
            else{assert!(result.is_err());}
        }
        for parent in ["relative","/library/../outside"]{
            assert!(crate::media::relative_file_path(parent,"file.bin").is_err());
        }
        assert_eq!(crate::media::relative_file_path("C:\\Movies\\Title","movie.mkv").unwrap(),"C:/Movies/Title/movie.mkv");
        assert_eq!(crate::media::relative_file_path("//host/share/Artist","Album\\track.flac").unwrap(),"//host/share/Artist/Album/track.flac");
    }
    #[test]fn wrong_service_unknown_version_duplicate_and_partial_inventory_fail_closed(){
        let t=tempfile::tempdir().unwrap();let c=config(Service::Sonarr,t.path());
        for (app,ver) in [("Radarr","4.0"),("Sonarr","99.0")]{
            let mut m=Mock{items:vec![(Request::Status,json!({"appName":app,"version":ver}))].into()};
            assert!(detect(&c,&mut m).is_err());
        }
        for rows in [json!([{"id":1,"path":"/library/a","size":1},{"id":1,"path":"/library/b","size":1}]),json!([{"id":1,"seriesId":8,"path":"/library/a","size":1}]),json!({"error":"secret response"}),json!([{"id":1,"size":1}])]{
            let mut m=Mock{items:vec![(Request::Status,json!({"appName":"Sonarr","version":"4.0"})),(Request::Parents,json!([{"id":7}])),(Request::Files(7),rows)].into()};
            assert!(inventory(&c,&mut m).is_err());
        }
        let mut m=Mock{items:vec![(Request::Status,json!({"appName":"Sonarr","version":"4.0"})),(Request::Parents,json!([{"id":7}]))].into()};
        assert!(inventory(&c,&mut m).is_err());
        assert!(ApiKey::new("bad\r\nheader").is_err());
    }
}

#[cfg(test)]
#[test]
fn scoped_paths_select_only_component_boundary(){
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::Paths{roots:vec!["/tv".into()],parent_ids:vec![7],paths:vec!["/tv/show/season1".into()]},mappings:vec![]};
    c.validate().unwrap();
    assert!(c.allows_file(7,"/tv/show/season1/one.mkv").unwrap());
    assert!(!c.allows_file(7,"/tv/show/season10/one.mkv").unwrap());
    assert!(!c.allows_file(8,"/tv/show/season1/one.mkv").unwrap());
    assert!(c.allows_parent_file(7,"/tv/show/season10/one.mkv").unwrap());
}

#[cfg(test)]
#[test]
fn transient_retry_budget_and_permission_refusal(){
    use std::{cell::Cell,time::{Duration,Instant}};
    let time=Cell::new(Instant::now());
    let mut budget=Duration::from_millis(100);let mut attempts=0;
    let value=retry_transient_with(&mut budget,||{attempts+=1;time.set(time.get()+Duration::from_millis(10));if attempts==1{Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())}else{Ok(7)}},||time.get(),|delay|time.set(time.get()+delay)).unwrap();
    assert_eq!(value,7);assert_eq!(attempts,2);assert_eq!(budget,Duration::from_millis(35));
    let mut attempts=0;let failure=retry_transient::<()>(&mut std::time::Duration::from_secs(30),||{attempts+=1;Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())});
    assert!(failure.is_err());assert_eq!(attempts,1);
}

#[cfg(test)]
#[test]
fn retry_budget_expiry_and_cancellation_never_start_extra_attempt(){
    use std::{cell::Cell,time::{Duration,Instant},sync::{Arc,atomic::{AtomicBool,Ordering}}};
    let time=Cell::new(Instant::now());let mut attempts=0;let mut budget=Duration::from_millis(100);
    let result=retry_transient_with::<()>(&mut budget,||{attempts+=1;Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())},||time.get(),|delay|time.set(time.get()+delay+Duration::from_millis(100)));
    assert!(result.is_err());assert_eq!(attempts,1);assert!(budget.is_zero());
    let mut attempts=0;let mut zero=Duration::ZERO;
    let result=retry_transient::<()>(&mut zero,||{attempts+=1;Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())});
    assert!(result.is_err());assert_eq!(attempts,1);
    let flag=Arc::new(AtomicBool::new(false));
    let result=progress::cancellable(flag.clone(),||retry_transient(&mut Duration::from_secs(1),||{flag.store(true,Ordering::Relaxed);Ok(7)}));
    assert!(result.unwrap_err().to_string().contains("cancelled"));
}
