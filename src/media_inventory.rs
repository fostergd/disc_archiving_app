//! Project-local media inventory observations. Never modifies archive assignments,
//! recording evidence, source files or media managers.
use super::*;
use crate::{media::ConnectionSettings,media_api::{Review,MediaFile,FileState}};
use rusqlite::{Connection,OpenFlags,OptionalExtension,params};
const APP:i64=0x4441534d;
const MAX_SNAPSHOT:usize=256*1024*1024;
// A bounded review may refuse a very large history; never truncate it or
// infer that an omitted observation was resolved.
const MAX_HISTORY_READ:usize=1024*1024*1024;
const MAX_FILES:usize=500_000;

#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub enum Kind{AddedCandidate,MissingObservation,PossibleRename,PossibleUpgrade,IdentityConflict,AvailabilityChanged,LocalMetadataChanged}
#[derive(Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Change{
    pub kind:Kind,pub before_id:Option<u64>,pub after_id:Option<u64>,
    pub before_path:Option<String>,pub after_path:Option<String>,
}
#[derive(Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Snapshot{
    pub settings:ConnectionSettings,pub settings_sha256:String,pub project_revision:String,
    pub observed_utc_ms:u64,pub complete:bool,pub review:Review,
    pub previous_id:Option<i64>,pub changes:Vec<Change>,pub unchanged_metadata:usize,
}
#[derive(Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct PendingChange{pub observation_id:i64,pub observed_utc_ms:u64,pub change:Change}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AuditRow{pub instance:String,pub settings_sha256:String,pub sequence:i64,pub revision:String,pub utc_ms:u64,pub observation_id:i64,pub acknowledged:bool,pub kind:Kind,pub before_id:Option<u64>,pub after_id:Option<u64>}
pub struct View{pub snapshot:Option<Snapshot>,pub snapshot_id:Option<i64>,pub unresolved:Vec<PendingChange>,pub historical:Vec<PendingChange>,pub baseline_ids:HashSet<u64>,pub audit:Vec<AuditRow>,pub stale:bool,pub identity_changed:bool}
pub struct Attempt{id:i64,project:PathBuf,revision:String,settings:ConnectionSettings}
fn timestamp()->Result<u64>{
    Ok(u64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis())?)
}
fn fingerprint(c:&ConnectionSettings)->Result<String>{c.validate()?;Ok(format!("{:x}",Sha256::digest(serde_json::to_vec(c)?)))}
fn instance(c:&ConnectionSettings)->String{c.instance.to_ascii_lowercase()}
fn project_key(path:&Path)->Result<String>{
    let p=path.canonicalize()?;
    let s=p.to_str().context("Non-Unicode project path")?.to_owned();
    #[cfg(windows)]let s=s.to_lowercase();
    Ok(s)
}
pub fn database_path(project:&Path)->Result<PathBuf>{
    let p=project.canonicalize()?;
    let mut name=p.file_name().context("Invalid saved project path")?.to_os_string();
    name.push(".media.sqlite.dam");Ok(p.with_file_name(name))
}
fn check_project(project:&Path,revision:&str,c:&ConnectionSettings)->Result<()>{
    c.validate()?;
    let (p,r)=crate::project::load_revision(project)?;
    if r!=revision||!p.media_connections.contains(c){bail!("Saved project or media connection changed; reopen before inventory update");}
    Ok(())
}
fn regular(path:&Path)->Result<bool>{
    match std::fs::symlink_metadata(path){
        Ok(m) if m.is_file()&&!redirected(&m)=>Ok(true),
        Ok(_)=>bail!("Media inventory database path is not a regular file"),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),Err(e)=>Err(e.into()),
    }
}
fn open(project:&Path,write:bool)->Result<Option<Connection>>{
    let path=database_path(project)?;let owner=project_key(project)?;
    if !regular(&path)?{
        if !write{return Ok(None);}
        let temp=tempfile::NamedTempFile::new_in(path.parent().context("No database parent")?)?;
        {
            let db=Connection::open_with_flags(temp.path(),OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            db.execute_batch("PRAGMA synchronous=FULL; BEGIN IMMEDIATE;
                CREATE TABLE owner(path TEXT NOT NULL);
                CREATE TABLE attempts(id INTEGER PRIMARY KEY,instance TEXT NOT NULL,settings TEXT NOT NULL,
                revision TEXT NOT NULL,state INTEGER NOT NULL CHECK(state IN (0,1,2)),
                observed INTEGER NOT NULL,snapshot TEXT);
                CREATE INDEX by_instance ON attempts(instance,id);
                PRAGMA application_id=1145131853; PRAGMA user_version=1; COMMIT;")?;
            db.execute("INSERT INTO owner(path) VALUES(?1)",params![owner])?;
        }
        temp.as_file().sync_all()?;
        // Another cooperating process may create the same database first.
        match temp.persist_noclobber(&path){Ok(_)=>{},Err(e) if e.error.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.error.into())}
    }
    if !regular(&path)?{bail!("Media inventory database disappeared");}
    // Refuse redirected SQLite sidecars. The containing directory must remain trusted.
    for suffix in ["-journal","-wal","-shm"]{
        let mut name=path.as_os_str().to_os_string();name.push(suffix);let _=regular(Path::new(&name))?;
    }
    let db=Connection::open_with_flags(&path,if write{OpenFlags::SQLITE_OPEN_READ_WRITE}else{OpenFlags::SQLITE_OPEN_READ_ONLY})?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let app:i64=db.pragma_query_value(None,"application_id",|r|r.get(0))?;
    let ver:i64=db.pragma_query_value(None,"user_version",|r|r.get(0))?;
    if app!=APP||ver!=1{bail!("Not a supported media inventory database");}
    let stored:String=db.query_row("SELECT path FROM owner",[],|r|r.get(0))?;
    if stored!=owner{bail!("Media inventory belongs to a different saved project");}
    if write{db.execute_batch("PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS owner_reviews(kind TEXT NOT NULL, identity TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(kind,identity));")?;}
    Ok(Some(db))
}
/// A read-only check for any historical attempt, including incomplete ones.
pub fn has_instance_history(project:&Path,id:&str)->Result<bool>{
    let Some(db)=open(project,false)? else{return Ok(false);};
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM attempts WHERE instance=?1)",params![id.to_ascii_lowercase()],|r|r.get::<_,bool>(0))?)
}
/// Hold the observation writer lock across explicit replacement of an
/// unused connection. Begin/begin_group recheck revision under this lock.
pub(crate) fn without_instance_history<T>(project:&Path,id:&str,f:impl FnOnce()->Result<T>)->Result<T>{
    without_instances_history(project,&[id.to_owned()],f)
}
/// Check every removed provider in one transaction and retain the lock until
/// the caller's project replacement completes. A fresh empty sidecar may
/// be initialized to coordinate a first observation. Never delete attempts.
pub(crate) fn without_instances_history<T>(project:&Path,ids:&[String],f:impl FnOnce()->Result<T>)->Result<T>{
    if ids.is_empty(){return f();}
    let mut db=open(project,true)?.context("Media inventory database missing")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for id in ids{
        let exists=tx.query_row("SELECT EXISTS(SELECT 1 FROM attempts WHERE instance=?1)",params![id.to_ascii_lowercase()],|r|r.get::<_,bool>(0))?;
        if exists{bail!("Provider has observation history; retain its identity and configure a distinct provider ID");}
    }
    let result=f();
    // No observation rows are written by this guard. Drop releases the lock.
    drop(tx);result
}
pub fn begin(project:&Path,revision:&str,c:&ConnectionSettings)->Result<Attempt>{
    check_project(project,revision,c)?;
    let mut db=open(project,true)?.context("Media inventory database missing")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    check_project(project,revision,c)?;
    // An interrupted/older attempt cannot supersede a newer explicit review.
    tx.execute("UPDATE attempts SET state=2 WHERE instance=?1 AND state=0",params![instance(c)])?;
    tx.execute("INSERT INTO attempts(instance,settings,revision,state,observed) VALUES(?1,?2,?3,0,?4)",
        params![instance(c),fingerprint(c)?,revision,timestamp()?])?;
    let id=tx.last_insert_rowid();tx.commit()?;
    Ok(Attempt{id,project:project.canonicalize()?,revision:revision.into(),settings:c.clone()})
}
/// Register every explicitly requested provider in one transaction before
/// starting network work. Unchecked providers cannot masquerade as fresh
/// after cancellation, including after reopening the project.
pub fn begin_group(project:&Path,revision:&str,connections:&[ConnectionSettings])->Result<Vec<Attempt>>{
    if connections.is_empty(){return Ok(vec![]);}
    crate::media::validate_connections(connections)?;
    let (p,actual)=crate::project::load_revision(project)?;
    if actual!=revision||p.media_connections!=connections{bail!("Saved provider selection changed");}
    let canonical=project.canonicalize()?;
    let mut db=open(project,true)?.context("Media inventory database missing")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if crate::project::load_revision(project)?.1!=revision{bail!("Saved project changed");}
    let mut attempts=Vec::with_capacity(connections.len());
    for c in connections{
        tx.execute("UPDATE attempts SET state=2 WHERE instance=?1 AND state=0",params![instance(c)])?;
        tx.execute("INSERT INTO attempts(instance,settings,revision,state,observed) VALUES(?1,?2,?3,0,?4)",params![instance(c),fingerprint(c)?,revision,timestamp()?])?;
        attempts.push(Attempt{id:tx.last_insert_rowid(),project:canonical.clone(),revision:revision.into(),settings:c.clone()});
    }
    if crate::project::load_revision(project)?.1!=revision{bail!("Saved project changed during group preparation");}
    tx.commit()?;Ok(attempts)
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct SourceCounts{pub files:usize,pub bytes:u64,pub ready:usize,pub blocked:usize,pub changes:usize}
impl SourceCounts{
    pub fn from_snapshot(s:&Snapshot)->Self{
        let ready=s.review.files.iter().filter(|f|f.state==FileState::Ready&&f.modified.is_some()).count();
        Self{files:s.review.files.len(),bytes:s.review.files.iter().fold(0u64,|n,f|n.saturating_add(f.bytes)),ready,blocked:s.review.files.len()-ready,changes:s.changes.len()}
    }
}
fn validate_review(c:&ConnectionSettings,r:&Review)->Result<()>{
    c.validate()?;
    if r.version.application!=c.service.label()||r.version.api!=match c.service{crate::media::Service::Lidarr=>"v1",_=>"v3"}||r.files.len()>MAX_FILES{bail!("Invalid media review identity or size");}
    let mut ids=HashSet::new();
    for f in &r.files{
        progress::checkpoint()?;
        if f.instance!=c.instance||f.service!=c.service||f.file_id==0||f.parent_id==0||f.remote_path.is_empty()||!ids.insert(f.file_id){bail!("Invalid or duplicate media review file identity");}
        if !c.allows_file(f.parent_id,&f.remote_path)?{bail!("Media observation file outside saved scope");}
        let expected=c.map_path_validated(&f.remote_path).ok();
        if f.local_path!=expected||((f.state==FileState::Unmapped)!=expected.is_none()){bail!("Media review mapping identity changed");}
    }
    Ok(())
}
fn decode(s:String,c:&ConnectionSettings)->Result<Snapshot>{
    if s.len()>MAX_SNAPSHOT{bail!("Media snapshot exceeds size limit");}
    let v:Snapshot=serde_json::from_str(&s).map_err(|_|anyhow::anyhow!("Invalid saved media snapshot"))?;
    if !v.complete||v.settings!=*c||v.settings_sha256!=fingerprint(c)?{bail!("Saved media snapshot identity mismatch");}
    validate_review(c,&v.review)?;Ok(v)
}
fn latest(db:&Connection,c:&ConnectionSettings)->Result<Option<(i64,String,i64)>>{
    Ok(db.query_row("SELECT id,settings,state FROM attempts WHERE instance=?1 ORDER BY id DESC LIMIT 1",params![instance(c)],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
}
fn success(db:&Connection,c:&ConnectionSettings)->Result<Option<(i64,String,String)>>{
    Ok(db.query_row("SELECT id,settings,snapshot FROM attempts WHERE instance=?1 AND state=1 ORDER BY id DESC LIMIT 1",params![instance(c)],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
}
pub fn load(project:&Path,revision:&str,c:&ConnectionSettings)->Result<View>{
    check_project(project,revision,c)?;
    let Some(mut db)=open(project,false)? else{return Ok(View{snapshot:None,snapshot_id:None,unresolved:vec![],historical:vec![],baseline_ids:HashSet::new(),audit:vec![],stale:true,identity_changed:false});};
    let mut view=View{snapshot:None,snapshot_id:None,unresolved:vec![],historical:vec![],baseline_ids:HashSet::new(),audit:vec![],stale:true,identity_changed:false};
    // Read one consistent database generation, including the linked historical
    // changes. A later refresh cannot mix its rows into this review.
    let tx=db.transaction()?;
    let fp=fingerprint(c)?;
    let last=latest(&tx,c)?;
    if let Some((id,settings,raw))=success(&tx,c)?{
        if settings==fp{
            let snapshot=decode(raw,c)?;
            let (events,baseline)=unresolved(&tx,c,id,&snapshot)?;
            view.historical=events;view.baseline_ids=baseline;
            view.audit=audit_rows(&tx,c,&view.historical)?;
            view.unresolved=view.historical.clone();
            if has_reviews(&tx)?{
                let mut keep=Vec::new();
                for event in view.unresolved.drain(..){
                    if !has_review(&tx,"ack",&event_key(c,&event)?)?{keep.push(event);}
                }
                view.unresolved=keep;
            }
            view.snapshot_id=Some(id);view.snapshot=Some(snapshot);
            view.stale=!last.as_ref().is_some_and(|(n,f,state)|*n==id&&f==&fp&&*state==1);
        }else{view.identity_changed=true;}
    }
    if last.as_ref().is_some_and(|(_,f,_)|f!=&fp){view.identity_changed=true;view.stale=true;}
    tx.commit()?;check_project(project,revision,c)?;Ok(view)
}
// No automatic acknowledgement: preserve each historical event until a
// separate explicit resolution workflow exists. Follow only the current
// identity chain, so a changed URL/mapping cannot inherit older claims.
fn unresolved(db:&Connection,c:&ConnectionSettings,id:i64,snapshot:&Snapshot)->Result<(Vec<PendingChange>,HashSet<u64>)>{
    const MAX_EVENTS:usize=1_000_000;
    const MAX_CHAIN:usize=10_000;
    let mut events=Vec::new();let mut cursor=id;let mut prior=snapshot.previous_id;
    let mut depth=0;let mut baseline=HashSet::new();let mut decoded_bytes=0usize;let fp=fingerprint(c)?;let inst=instance(c);
    if prior.is_none(){baseline.extend(snapshot.review.files.iter().map(|f|f.file_id));}
    let mut append=|id:i64,s:&Snapshot|->Result<()>{
        if s.changes.len()>MAX_EVENTS-events.len(){bail!("Unresolved media review exceeds safe event limit; history retained");}
        events.extend(s.changes.iter().cloned().map(|change|PendingChange{observation_id:id,observed_utc_ms:s.observed_utc_ms,change}));Ok(())
    };
    append(id,snapshot)?;
    while let Some(n)=prior{
        progress::checkpoint()?;depth+=1;
        if depth>MAX_CHAIN||n<=0||n>=cursor{bail!("Media observation chain exceeds limit or is invalid");}
        let raw:String=db.query_row("SELECT snapshot FROM attempts WHERE id=?1 AND instance=?2 AND settings=?3 AND state=1",
            params![n,inst,fp],|r|r.get(0))?;
        decoded_bytes=decoded_bytes.saturating_add(raw.len());
        if decoded_bytes>MAX_HISTORY_READ{bail!("Historical review exceeds safe read budget; history retained");}
        let s=decode(raw,c)?;
        append(n,&s)?;cursor=n;prior=s.previous_id;
        if prior.is_none(){baseline.extend(s.review.files.iter().map(|f|f.file_id));}
    }
    // Newest observations first, order within each observation remains stable.
    Ok((events,baseline))
}
fn audit_rows(db:&Connection,c:&ConnectionSettings,events:&[PendingChange])->Result<Vec<AuditRow>>{
    let exists=db.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='acknowledgement_log'",[],|r|r.get::<_,i64>(0)).optional()?.is_some();
    if !exists{return Ok(vec![]);}
    let keys=events.iter().map(|e|Ok((event_key(c,e)?,e))).collect::<Result<HashMap<_,_>>>()?;
    let mut q=db.prepare("SELECT id,identity,payload FROM acknowledgement_log ORDER BY id DESC")?;
    let mut rows=q.query([])?;let mut result=Vec::new();
    while let Some(row)=rows.next()?{
        let key:String=row.get(1)?;
        if let Some(event)=keys.get(&key){
            if result.len()>=1_000_000{bail!("Acknowledgement audit exceeds review limit; history retained");}
            let raw:String=row.get(2)?;
            let (revision,utc_ms,stored,acknowledged):(String,u64,PendingChange,bool)=serde_json::from_str(&raw)?;
            if &stored!=*event{bail!("Invalid acknowledgement audit identity");}
            result.push(AuditRow{instance:c.instance.clone(),settings_sha256:fingerprint(c)?,sequence:row.get(0)?,revision,utc_ms,observation_id:stored.observation_id,acknowledged,kind:stored.change.kind,before_id:stored.change.before_id,after_id:stored.change.after_id});
        }
    }
    Ok(result)
}
pub fn project_audit(project:&Path,rev:&str)->Result<Vec<AuditRow>>{
    if crate::project::load_revision(project)?.1!=rev{bail!("Project changed");}
    let Some(mut db)=open(project,false)?else{return Ok(vec![]);};
    let tx=db.transaction()?;
    let exists=tx.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='acknowledgement_log'",[],|r|r.get::<_,i64>(0)).optional()?.is_some();
    if !exists{return Ok(vec![]);}
    let mut result=vec![];
    let mut decoded_bytes=0usize;
    // Keep only one observation in memory. Adjacent actions concerning that
    // observation reuse it; other observations are subject to the read budget.
    let mut cached:Option<(i64,Snapshot)>=None;
    {
        let mut q=tx.prepare("SELECT id,identity,payload FROM acknowledgement_log ORDER BY id DESC")?;
        let mut rows=q.query([])?;
        while let Some(row)=rows.next()?{
            progress::checkpoint()?;
            if result.len()>=1_000_000{bail!("Project audit exceeds safe review limit");}
            let key:String=row.get(1)?;let raw:String=row.get(2)?;
            let (revision,utc_ms,event,acknowledged):(String,u64,PendingChange,bool)=serde_json::from_str(&raw)?;
            if cached.as_ref().is_none_or(|(id,_)|*id!=event.observation_id){
                let snapshot_raw:String=tx.query_row("SELECT snapshot FROM attempts WHERE id=?1 AND state=1",params![event.observation_id],|r|r.get(0))?;
                decoded_bytes=decoded_bytes.saturating_add(snapshot_raw.len());
                if snapshot_raw.len()>MAX_SNAPSHOT||decoded_bytes>MAX_HISTORY_READ{bail!("Audit exceeds safe read budget; history retained");}
                cached=Some((event.observation_id,serde_json::from_str(&snapshot_raw)?));
            }
            let snapshot=&cached.as_ref().unwrap().1;
            let c=&snapshot.settings;let fp=fingerprint(c)?;
            if fp!=snapshot.settings_sha256||!snapshot.complete||snapshot.observed_utc_ms!=event.observed_utc_ms||!snapshot.changes.contains(&event.change)||event_key(c,&event)?!=key{bail!("Audit observation identity mismatch");}
            result.push(AuditRow{instance:c.instance.clone(),settings_sha256:fp,sequence:row.get(0)?,revision,utc_ms,observation_id:event.observation_id,acknowledged,kind:event.change.kind,before_id:event.change.before_id,after_id:event.change.after_id});
        }
    }
    tx.commit()?;
    if crate::project::load_revision(project)?.1!=rev{bail!("Project changed");}Ok(result)
}
fn has_reviews(db:&Connection)->Result<bool>{
    Ok(db.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='owner_reviews'",[],|r|r.get::<_,i64>(0)).optional()?.is_some())
}
fn has_review(db:&Connection,kind:&str,key:&str)->Result<bool>{
    Ok(db.query_row("SELECT 1 FROM owner_reviews WHERE kind=?1 AND identity=?2",params![kind,key],|r|r.get::<_,i64>(0)).optional()?.is_some())
}
fn event_key(c:&ConnectionSettings,event:&PendingChange)->Result<String>{
    Ok(format!("{:x}",Sha256::digest(serde_json::to_vec(&(fingerprint(c)?,event))?)))
}
fn require_latest(db:&Connection,c:&ConnectionSettings,id:i64)->Result<()>{
    if latest(db,c)?!=Some((id,fingerprint(c)?,1)){bail!("Observation stale or superseded");}Ok(())
}
/// Owner acknowledgement is not a declaration of archived content.
pub fn acknowledge(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,event:&PendingChange)->Result<()>{
    set_acknowledged(project,rev,c,id,event,true)
}
pub fn reverse_acknowledgement(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,event:&PendingChange)->Result<()>{
    set_acknowledged(project,rev,c,id,event,false)
}
fn set_acknowledged(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,event:&PendingChange,ack:bool)->Result<()>{
    let view=load(project,rev,c)?;
    if view.stale||view.snapshot_id!=Some(id)||!view.historical.contains(event)||view.unresolved.contains(event)!=ack{bail!("Change is not eligible for this acknowledgement action");}
    let mut db=open(project,true)?.context("Missing inventory database")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    require_latest(&tx,c,id)?;check_project(project,rev,c)?;
    let key=event_key(c,event)?;
    if has_review(&tx,"ack",&key)?==ack{bail!("Acknowledgement state changed");}
    let payload=serde_json::to_string(&(rev,timestamp()?,event,ack))?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS acknowledgement_log(id INTEGER PRIMARY KEY,identity TEXT NOT NULL,payload TEXT NOT NULL);")?;
    tx.execute("INSERT INTO acknowledgement_log(identity,payload) VALUES(?1,?2)",params![key,payload])?;
    if ack{tx.execute("INSERT INTO owner_reviews(kind,identity,payload) VALUES('ack',?1,?2)",params![key,payload])?;}
    else{tx.execute("DELETE FROM owner_reviews WHERE kind='ack' AND identity=?1",params![key])?;}
    tx.commit()?;Ok(())
}
#[derive(Clone,Serialize,Deserialize,PartialEq,Eq)]
pub struct SavedEvidence{
    pub observation_id:i64,pub project_revision:String,pub settings_sha256:String,
    pub reviewed_utc_ms:u64,pub shared:Option<PathBuf>,pub report:crate::media_match::MatchReport,
}
fn evidence_key_for_fingerprint(fp:&str,id:i64,file:u64,rev:&str)->Result<String>{
    Ok(format!("{:x}",Sha256::digest(serde_json::to_vec(&(fp,id,file,rev))?)))
}
#[cfg(test)]
#[test]
fn cached_fingerprint_receipt_key_is_legacy_compatible(){
    let c=ConnectionSettings{instance:"fixture".into(),service:crate::media::Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![]};
    let fp=fingerprint(&c).unwrap();let rev="revision";let id=7i64;let file=42u64;
    let legacy=format!("{:x}",Sha256::digest(serde_json::to_vec(&(fp.clone(),id,file,rev)).unwrap()));
    assert_eq!(evidence_key_for_fingerprint(&fp,id,file,rev).unwrap(),legacy);
    assert_eq!(evidence_key(&c,id,file,rev).unwrap(),legacy);
}
fn evidence_key(c:&ConnectionSettings,id:i64,file:u64,rev:&str)->Result<String>{
    evidence_key_for_fingerprint(&fingerprint(c)?,id,file,rev)
}
pub fn review_and_store(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,file:u64,shared:Option<&Path>)->Result<SavedEvidence>{
    let report=crate::media_match::inspect(project,rev,c,id,file,shared)?;
    progress::checkpoint()?;
    let evidence=SavedEvidence{observation_id:id,project_revision:rev.into(),settings_sha256:fingerprint(c)?,
        reviewed_utc_ms:timestamp()?,shared:shared.map(Path::to_path_buf),report};
    let mut db=open(project,true)?.context("Missing inventory database")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    require_latest(&tx,c,id)?;check_project(project,rev,c)?;
    tx.execute("INSERT INTO owner_reviews(kind,identity,payload) VALUES('checksum',?1,?2) ON CONFLICT(kind,identity) DO UPDATE SET payload=excluded.payload",
        params![evidence_key(c,id,file,rev)?,serde_json::to_string(&evidence)?])?;
    tx.commit()?;Ok(evidence)
}
/// Commit evidence for one observation together, only after the whole
/// batch has passed identity checks. No plan, declaration or journal edits.
pub fn review_batch_and_store(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,files:&[u64],shared:Option<&Path>)->Result<Vec<SavedEvidence>>{
    #[cfg(test)] let inspect_started=std::time::Instant::now();
    let reports=crate::media_match::inspect_many(project,rev,c,id,files,shared)?;
    #[cfg(test)] if files.len()==crate::media_append::MAX_BATCH{println!("FULL_BATCH_STAGE stage=checksum_inspect elapsed_ms={}",inspect_started.elapsed().as_millis());}
    #[cfg(test)] let store_started=std::time::Instant::now();
    progress::checkpoint()?;
    let fp=fingerprint(c)?;let reviewed_utc_ms=timestamp()?;
    let evidence:Vec<_>=reports.into_iter().map(|report|SavedEvidence{observation_id:id,project_revision:rev.into(),settings_sha256:fp.clone(),reviewed_utc_ms,shared:shared.map(Path::to_path_buf),report}).collect();
    let mut db=open(project,true)?.context("Missing inventory database")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    require_latest(&tx,c,id)?;check_project(project,rev,c)?;
    {
        // Compile SQL once per bounded transaction rather than for every file.
        let mut insert=tx.prepare("INSERT INTO owner_reviews(kind,identity,payload) VALUES('checksum',?1,?2) ON CONFLICT(kind,identity) DO UPDATE SET payload=excluded.payload")?;
        for e in &evidence{
            progress::checkpoint()?;
            insert.execute(params![evidence_key_for_fingerprint(&fp,id,e.report.file_id,rev)?,serde_json::to_string(e)?])?;
        }
    }
    check_project(project,rev,c)?;require_latest(&tx,c,id)?;progress::checkpoint()?;tx.commit()?;
    #[cfg(test)] if files.len()==crate::media_append::MAX_BATCH{println!("FULL_BATCH_STAGE stage=checksum_store elapsed_ms={}",store_started.elapsed().as_millis());}
    Ok(evidence)
}
pub(crate) fn saved_evidence_many(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,files:&[u64])->Result<Vec<SavedEvidence>>{
    check_project(project,rev,c)?;
    let mut db=open(project,false)?.context("Missing inventory database")?;
    let tx=db.transaction()?;
    require_latest(&tx,c,id)?;
    if !has_reviews(&tx)?{bail!("Review selected checksum first");}
    let fp=fingerprint(c)?;
    let mut evidence=Vec::with_capacity(files.len());
    #[cfg(test)] let read_started=std::time::Instant::now();
    {
        let mut select=tx.prepare("SELECT payload FROM owner_reviews WHERE kind='checksum' AND identity=?1")?;
        for file in files{
            progress::checkpoint()?;
            let raw:String=select.query_row(params![evidence_key_for_fingerprint(&fp,id,*file,rev)?],|r|r.get(0)).optional()?.context("Review selected checksum first")?;
            let e:SavedEvidence=serde_json::from_str(&raw)?;
            if e.observation_id!=id||e.project_revision!=rev||e.settings_sha256!=fp||e.report.file_id!=*file{bail!("Stored review identity mismatch");}
            evidence.push(e);
        }
    }
    tx.commit()?;check_project(project,rev,c)?;
    #[cfg(test)] if files.len()==crate::media_append::MAX_BATCH{println!("FULL_BATCH_STAGE stage=receipt_read elapsed_ms={}",read_started.elapsed().as_millis());}
    Ok(evidence)
}
pub fn saved_evidence(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,file:u64)->Result<SavedEvidence>{
    check_project(project,rev,c)?;
    let db=open(project,false)?.context("Missing inventory database")?;
    require_latest(&db,c,id)?;
    if !has_reviews(&db)?{bail!("Review selected checksum first");}
    let raw:String=db.query_row("SELECT payload FROM owner_reviews WHERE kind='checksum' AND identity=?1",
        params![evidence_key(c,id,file,rev)?],|r|r.get(0)).optional()?.context("Review selected checksum first")?;
    let e:SavedEvidence=serde_json::from_str(&raw)?;
    if e.observation_id!=id||e.project_revision!=rev||e.settings_sha256!=fingerprint(c)?||e.report.file_id!=file{bail!("Stored review identity mismatch");}
    Ok(e)
}
pub fn page_bounds(total:usize,page:usize)->(usize,usize,usize){
    let last=total.saturating_sub(1)/100;let page=page.min(last);(page,last,page*100)
}
fn change(kind:Kind,a:Option<&MediaFile>,b:Option<&MediaFile>)->Change{
    Change{kind,before_id:a.map(|v|v.file_id),after_id:b.map(|v|v.file_id),
        before_path:a.map(|v|v.remote_path.clone()),after_path:b.map(|v|v.remote_path.clone())}
}
// A stable API file ID is not proof of content. Different IDs within the same
// parent may be replacements, but never automatically treat them as new files.
fn compare(old:&Review,new:&Review)->(Vec<Change>,usize){
    let a:HashMap<_,_>=old.files.iter().map(|f|(f.file_id,f)).collect();
    let b:HashMap<_,_>=new.files.iter().map(|f|(f.file_id,f)).collect();
    let mut gone:HashMap<u64,Vec<&MediaFile>>=HashMap::new();
    let mut added:HashMap<u64,Vec<&MediaFile>>=HashMap::new();
    for f in &old.files{if !b.contains_key(&f.file_id){gone.entry(f.parent_id).or_default().push(f);}}
    for f in &new.files{if !a.contains_key(&f.file_id){added.entry(f.parent_id).or_default().push(f);}}
    let mut changes=vec![];let mut same=0;let mut matched=HashSet::new();
    for f in &new.files{
        if let Some(&prior)=a.get(&f.file_id){
            let kind=if prior.parent_id!=f.parent_id{Some(Kind::IdentityConflict)}
                else if prior.bytes!=f.bytes{Some(Kind::PossibleUpgrade)}
                else if prior.remote_path!=f.remote_path||prior.local_path!=f.local_path{Some(Kind::PossibleRename)}
                else if prior.state!=f.state{Some(Kind::AvailabilityChanged)}
                else if prior.modified!=f.modified{Some(Kind::LocalMetadataChanged)}
                else{None};
            if let Some(k)=kind{changes.push(change(k,Some(prior),Some(f)));}else{same+=1;}
        }else if let Some(old_rows)=gone.get(&f.parent_id){
            // A unique removed and added file within one parent is a candidate
            // replacement only; ambiguous many-to-many changes remain conflicts.
            if old_rows.len()==1&&added.get(&f.parent_id).is_some_and(|v|v.len()==1){
                let prior=old_rows[0];matched.insert(prior.file_id);
                changes.push(change(Kind::PossibleUpgrade,Some(prior),Some(f)));
            }else{changes.push(change(Kind::IdentityConflict,None,Some(f)));}
        }else{changes.push(change(Kind::AddedCandidate,None,Some(f)));}
    }
    for f in &old.files{if !b.contains_key(&f.file_id)&&!matched.contains(&f.file_id){changes.push(change(Kind::MissingObservation,Some(f),None));}}
    (changes,same)
}
pub fn finish(attempt:&Attempt,review:Review)->Result<Snapshot>{
    progress::checkpoint()?;
    let c=&attempt.settings;validate_review(c,&review)?;
    check_project(&attempt.project,&attempt.revision,c)?;
    let mut db=open(&attempt.project,true)?.context("Media inventory database missing")?;
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let fp=fingerprint(c)?;
    if latest(&tx,c)?!=Some((attempt.id,fp.clone(),0)){bail!("Media inventory attempt is stale or superseded");}
    let previous_settings:Option<String>=tx.query_row("SELECT settings FROM attempts WHERE instance=?1 AND id<?2 ORDER BY id DESC LIMIT 1",params![instance(c),attempt.id],|r|r.get(0)).optional()?;
    let prior=match success(&tx,c)?{
        Some((id,settings,raw)) if settings==fp&&previous_settings.as_ref()==Some(&fp)=>Some((id,decode(raw,c)?)),
        _=>None,
    };
    let (changes,unchanged_metadata)=prior.as_ref().map(|(_,s)|compare(&s.review,&review)).unwrap_or_default();
    let snapshot=Snapshot{settings:c.clone(),settings_sha256:fp,project_revision:attempt.revision.clone(),
        observed_utc_ms:timestamp()?,complete:true,review,previous_id:prior.map(|(id,_)|id),changes,unchanged_metadata};
    let raw=serde_json::to_string(&snapshot)?;
    if raw.len()>MAX_SNAPSHOT{bail!("Media snapshot exceeds size limit");}
    check_project(&attempt.project,&attempt.revision,c)?;
    progress::checkpoint()?;
    if tx.execute("UPDATE attempts SET state=1,observed=?1,snapshot=?2 WHERE id=?3 AND state=0",params![snapshot.observed_utc_ms,raw,attempt.id])?!=1{bail!("Media inventory attempt was superseded");}
    tx.commit()?;Ok(snapshot)
}
pub fn fail(attempt:&Attempt)->Result<()>{
    let db=open(&attempt.project,true)?.context("Media inventory database missing")?;
    // A late failure cannot invalidate a different attempt or a committed review.
    db.execute("UPDATE attempts SET state=2 WHERE id=?1 AND state=0",params![attempt.id])?;Ok(())
}
/// Only a completed GET sequence can replace the latest observation. Failed
/// validation/transport retains the last successful snapshot on disk.
pub fn refresh(attempt:&Attempt,transport:&mut impl crate::media_api::GetTransport)->Result<Snapshot>{
    let result=(||{
        let (p,revision)=crate::project::load_revision(&attempt.project)?;
        if revision!=attempt.revision{bail!("Project changed before media refresh");}
        crate::media_api::inventory_with_retry(&attempt.settings,transport,p.media_retry_seconds.unwrap_or(30)).and_then(|r|finish(attempt,r))
    })();
    if result.is_err(){fail(attempt)?;}
    result
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::media::{Service,Mapping};
    use crate::media_api::{Version,GetTransport,Request};
    fn fixture(t:&tempfile::TempDir)->(PathBuf,String,ConnectionSettings){
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),
            scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:t.path().to_owned()}]};
        let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        let path=t.path().join("project.json.das");let rev=crate::project::save_new_revision(&path,&p).unwrap();(path,rev,c)
    }
    fn file(c:&ConnectionSettings,id:u64,parent:u64,name:&str,bytes:u64)->MediaFile{
        let remote_path=format!("/tv/{name}");
        MediaFile{instance:c.instance.clone(),service:c.service,parent_id:parent,file_id:id,local_path:c.map_path(&remote_path).ok(),
            remote_path,bytes,state:FileState::Unavailable,modified:None}
    }
    fn review(files:Vec<MediaFile>)->Review{Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}}
    struct Failed;
    impl GetTransport for Failed{fn get(&mut self,_:Request)->Result<Vec<u8>>{bail!("Synthetic unavailable")}}
    #[test]fn scope_change_starts_new_baseline_and_preserves_old_observation(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        let old=begin(&p,&r,&c).unwrap();finish(&old,review(vec![file(&c,1,1,"one",3),file(&c,2,2,"two",3)])).unwrap();
        let mut scoped=c.clone();scoped.scope=crate::media::Scope::Selected{roots:vec!["/tv".into()],parent_ids:vec![1]};
        let mut project=crate::project::load(&p).unwrap();project.media_connections=vec![scoped.clone()];
        let next=crate::project::save_revision(&p,&r,&project).unwrap();
        assert!(load(&p,&next,&scoped).unwrap().identity_changed);
        let bad=begin(&p,&next,&scoped).unwrap();assert!(finish(&bad,review(vec![file(&scoped,2,2,"two",3)])).is_err());fail(&bad).unwrap();
        let a=begin(&p,&next,&scoped).unwrap();let s=finish(&a,review(vec![file(&scoped,1,1,"one",3)])).unwrap();
        assert!(s.previous_id.is_none()&&s.changes.is_empty());
        let db=open(&p,false).unwrap().unwrap();let count:i64=db.query_row("SELECT count(*) FROM attempts WHERE state=1",[],|r|r.get(0)).unwrap();assert_eq!(count,2);
        let raw=serde_json::to_value(&c).unwrap();assert!(raw.get("scope").is_none());assert!(serde_json::from_value::<ConnectionSettings>(raw).unwrap()==c);
        // A failed attempt in a different scope must not bridge the old
        // chain when the original selection is restored.
        let mut project=crate::project::load(&p).unwrap();project.media_connections=vec![c.clone()];
        let restored=crate::project::save_revision(&p,&next,&project).unwrap();
        let again=begin(&p,&restored,&c).unwrap();let s=finish(&again,review(vec![file(&c,1,1,"one",3)])).unwrap();
        assert!(s.previous_id.is_none()&&s.changes.is_empty());
    }
    #[test]fn cancelled_refresh_retains_previous_complete_observation(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        struct CancelAfterStatus(Arc<AtomicBool>);
        impl GetTransport for CancelAfterStatus{
            fn get(&mut self,r:Request)->Result<Vec<u8>>{
                assert_eq!(r,Request::Status);self.0.store(true,Ordering::Relaxed);
                Ok(br#"{"appName":"Sonarr","version":"4.0.0"}"#.to_vec())
            }
        }
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        let first=begin(&p,&r,&c).unwrap();let saved=finish(&first,review(vec![file(&c,1,1,"old",3)])).unwrap();
        let next=begin(&p,&r,&c).unwrap();let flag=Arc::new(AtomicBool::new(false));
        let mut transport=CancelAfterStatus(flag.clone());
        let err=progress::cancellable(flag,||refresh(&next,&mut transport)).err().unwrap();
        assert!(err.to_string().contains("cancelled"));
        let view=load(&p,&r,&c).unwrap();assert!(view.stale);assert!(view.snapshot.unwrap()==saved);
        assert!(finish(&next,review(vec![])).is_err());
        let final_attempt=begin(&p,&r,&c).unwrap();finish(&final_attempt,saved.review).unwrap();
        assert!(!load(&p,&r,&c).unwrap().stale);
    }
    #[test]fn large_synthetic_delta_is_complete_and_paginated(){
        let t=tempfile::tempdir().unwrap();let(_,_,c)=fixture(&t);
        let old=review((1..=10000).map(|id|file(&c,id,id,&format!("old-{id}"),3)).collect());
        let new=review((5001..=15000).map(|id|file(&c,id,id,&format!("old-{id}"),3)).collect());
        let(changes,same)=compare(&old,&new);
        assert_eq!(same,5000);assert_eq!(changes.len(),10000);
        assert_eq!(changes.iter().filter(|x|x.kind==Kind::AddedCandidate).count(),5000);
        assert_eq!(changes.iter().filter(|x|x.kind==Kind::MissingObservation).count(),5000);
        assert_eq!(page_bounds(changes.len(),usize::MAX),(99,99,9900));
    }
    #[test]fn persistent_snapshots_keep_previous_on_failure_and_reject_late_completion(){
        let t=tempfile::tempdir().unwrap();let (p,r,c)=fixture(&t);
        let before=std::fs::read(&p).unwrap();
        assert!(load(&p,&r,&c).unwrap().snapshot.is_none());
        assert!(!database_path(&p).unwrap().exists());
        let first=begin(&p,&r,&c).unwrap();let one=finish(&first,review(vec![file(&c,1,1,"a",1)])).unwrap();
        assert!(one.previous_id.is_none());
        let interrupted=begin(&p,&r,&c).unwrap();
        assert!(load(&p,&r,&c).unwrap().stale);
        let failed=begin(&p,&r,&c).unwrap();
        assert!(finish(&interrupted,review(vec![])).is_err());
        assert!(refresh(&failed,&mut Failed).is_err());
        let v=load(&p,&r,&c).unwrap();assert!(v.stale);assert!(v.snapshot.unwrap()==one);
        let next=begin(&p,&r,&c).unwrap();
        let two=finish(&next,review(vec![file(&c,1,1,"a",2)])).unwrap();
        fail(&failed).unwrap();let v=load(&p,&r,&c).unwrap();
        assert!(!v.stale);assert!(v.snapshot.unwrap()==two);
        assert_eq!(two.changes[0].kind,Kind::PossibleUpgrade);assert_eq!(two.previous_id,Some(first.id));
        assert_eq!(std::fs::read(&p).unwrap(),before);
    }
    #[test]fn identity_change_creates_new_baseline_and_preserves_older_rows(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        let a=begin(&p,&r,&c).unwrap();finish(&a,review(vec![file(&c,1,1,"a",1)])).unwrap();
        let mut changed=c.clone();changed.base_url="https://other.invalid".into();
        let mut project=crate::project::load(&p).unwrap();project.media_connections=vec![changed.clone()];
        let r=crate::project::save_revision(&p,&r,&project).unwrap();
        let v=load(&p,&r,&changed).unwrap();assert!(v.identity_changed&&v.snapshot.is_none()&&v.stale);
        let b=begin(&p,&r,&changed).unwrap();
        let s=finish(&b,review(vec![file(&changed,2,1,"b",1)])).unwrap();assert!(s.previous_id.is_none());
        let db=open(&p,false).unwrap().unwrap();
        let count:i64=db.query_row("SELECT count(*) FROM attempts WHERE state=1",[],|r|r.get(0)).unwrap();assert_eq!(count,2);
        let other=t.path().join("other.json.das");crate::project::save(&other,&project).unwrap();
        std::fs::copy(database_path(&p).unwrap(),database_path(&other).unwrap()).unwrap();
        assert!(open(&other,false).is_err());
    }
    #[test]fn conservative_delta_uses_ids_not_size_or_filename(){
        let t=tempfile::tempdir().unwrap();let(_,_,c)=fixture(&t);
        let old=review(vec![file(&c,1,1,"old",10),file(&c,2,2,"gone",10),file(&c,3,3,"upgrade",10),file(&c,4,4,"same",10),file(&c,5,5,"replace",10)]);
        let new=review(vec![file(&c,1,1,"renamed",10),file(&c,3,3,"upgrade",11),file(&c,4,4,"same",10),file(&c,6,5,"replace",10),file(&c,7,7,"new",10)]);
        let (changes,same)=compare(&old,&new);
        assert_eq!(same,1);assert_eq!(changes.iter().map(|v|v.kind).collect::<Vec<_>>(),vec![Kind::PossibleRename,Kind::PossibleUpgrade,Kind::PossibleUpgrade,Kind::AddedCandidate,Kind::MissingObservation]);
        assert_eq!(changes[2].before_id,Some(5));assert_eq!(changes[2].after_id,Some(6));
    }
    #[test]fn unresolved_events_survive_unchanged_refresh_and_reopen(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        let first=begin(&p,&r,&c).unwrap();finish(&first,review(vec![])).unwrap();
        let second=begin(&p,&r,&c).unwrap();
        let files=(1..=205).map(|id|file(&c,id,id,&format!("file-{id}"),1)).collect::<Vec<_>>();
        finish(&second,review(files.clone())).unwrap();
        let third=begin(&p,&r,&c).unwrap();finish(&third,review(files)).unwrap();
        let view=load(&p,&r,&c).unwrap();
        assert_eq!(view.snapshot_id,Some(third.id));assert_eq!(view.unresolved.len(),205);
        assert!(view.unresolved.iter().all(|e|e.observation_id==second.id&&e.change.kind==Kind::AddedCandidate));
        assert_eq!(page_bounds(205,99),(2,2,200));assert_eq!(page_bounds(0,99),(0,0,0));
        let event=view.unresolved[0].clone();
        acknowledge(&p,&r,&c,third.id,&event).unwrap();
        assert_eq!(load(&p,&r,&c).unwrap().unresolved.len(),204);
        assert!(acknowledge(&p,&r,&c,third.id,&event).is_err());
        let fourth=begin(&p,&r,&c).unwrap();finish(&fourth,review(view.snapshot.unwrap().review.files)).unwrap();
        assert_eq!(load(&p,&r,&c).unwrap().unresolved.len(),204);
        reverse_acknowledgement(&p,&r,&c,fourth.id,&event).unwrap();
        assert_eq!(load(&p,&r,&c).unwrap().unresolved.len(),205);
        assert!(reverse_acknowledgement(&p,&r,&c,fourth.id,&event).is_err());
        let audit=load(&p,&r,&c).unwrap().audit;
        assert_eq!(audit.len(),2);assert!(!audit[0].acknowledged&&audit[1].acknowledged);
        let(mut project,actual)=crate::project::load_revision(&p).unwrap();
        project.media_connections.clear();
        assert!(crate::project::save_revision(&p,&actual,&project).is_err());
        assert_eq!(project_audit(&p,&actual).unwrap(),audit);
        // Legacy projects can already lack a historical provider. Audit
        // remains readable in that state; new guarded saves cannot create it.
        std::fs::write(&p,serde_json::to_vec_pretty(&project).unwrap()).unwrap();
        let (_,next)=crate::project::load_revision(&p).unwrap();
        let all=project_audit(&p,&next).unwrap();assert_eq!(all,audit);
    }
    #[test]fn membership_removal_rechecks_late_attempt_and_preserves_other_members(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        let mut other=c.clone();other.instance="other".into();
        let(mut project,_)=crate::project::load_revision(&p).unwrap();
        project.media_connections.push(other.clone());
        let r=crate::project::save_revision(&p,&r,&project).unwrap();
        let before=std::fs::read(&p).unwrap();
        let mut draft=project.clone();draft.media_connections.clear();
        assert!(!has_instance_history(&p,&c.instance).unwrap());
        // Another session starts after the draft was prepared.
        let attempt=begin(&p,&r,&c).unwrap();
        assert!(crate::project::save_revision(&p,&r,&draft).is_err());
        assert_eq!(std::fs::read(&p).unwrap(),before);
        fail(&attempt).unwrap();
        assert!(crate::project::save_revision(&p,&r,&draft).is_err());
        assert_eq!(std::fs::read(&p).unwrap(),before);
        assert!(has_instance_history(&p,&c.instance).unwrap());
        assert!(!has_instance_history(&p,&other.instance).unwrap());
        draft.media_connections.push(c.clone());
        let next=crate::project::save_revision(&p,&r,&draft).unwrap();
        assert_eq!(crate::project::load_revision(&p).unwrap().0.media_connections,vec![c.clone()]);
        assert!(begin(&p,&r,&other).is_err());
        assert!(begin(&p,&next,&other).is_err());
        assert!(has_instance_history(&p,&c.instance).unwrap());
        assert!(!has_instance_history(&p,&other.instance).unwrap());
    }
    #[test]fn membership_guard_coordinates_first_observation_and_releases_writer(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);
        assert!(!database_path(&p).unwrap().exists());
        without_instances_history(&p,&[c.instance.clone()],||{
            let db=Connection::open_with_flags(database_path(&p)?,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            db.busy_timeout(std::time::Duration::ZERO)?;
            assert!(db.execute_batch("BEGIN IMMEDIATE").is_err());
            Ok(())
        }).unwrap();
        assert!(!has_instance_history(&p,&c.instance).unwrap());
        let mut draft=crate::project::load_revision(&p).unwrap().0;
        draft.media_connections.clear();
        let next=crate::project::save_revision(&p,&r,&draft).unwrap();
        assert!(begin(&p,&next,&c).is_err());
        let db=open(&p,false).unwrap().unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM attempts",[],|row|row.get::<_,i64>(0)).unwrap(),0);
    }
    #[test]fn timestamp_change_is_not_content_proof(){
        let t=tempfile::tempdir().unwrap();let(_,_,c)=fixture(&t);
        let mut f=file(&c,1,1,"a",1);f.modified=Some(std::time::UNIX_EPOCH);
        let old=review(vec![f.clone()]);f.modified=Some(std::time::UNIX_EPOCH+std::time::Duration::from_secs(1));
        let (changes,same)=compare(&old,&review(vec![f]));assert_eq!(same,0);assert_eq!(changes[0].kind,Kind::LocalMetadataChanged);
    }
    #[test]fn foreign_database_and_invalid_review_are_not_replaced(){
        let t=tempfile::tempdir().unwrap();let(p,r,c)=fixture(&t);let path=database_path(&p).unwrap();
        std::fs::write(&path,b"foreign").unwrap();assert!(begin(&p,&r,&c).is_err());assert_eq!(std::fs::read(&path).unwrap(),b"foreign");
        std::fs::remove_file(&path).unwrap();let a=begin(&p,&r,&c).unwrap();
        assert!(finish(&a,review(vec![file(&c,1,1,"a",1),file(&c,1,1,"b",1)])).is_err());
        assert!(load(&p,&r,&c).unwrap().snapshot.is_none());
    }
}

#[cfg(test)]
#[test]
fn group_attempts_make_unchecked_providers_stale_without_discarding_observations(){
    use crate::media::{Service,Scope};
    let t=tempfile::tempdir().unwrap();let project=t.path().join("group.json.das");
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let mut p=crate::project::Project::default();p.media_connections=vec![a.clone(),b.clone()];
    crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
    let review=|c:&ConnectionSettings|Review{version:crate::media_api::Version{application:c.service.label().into(),version:"4.0".into(),api:if c.service==Service::Lidarr{"v1".into()}else{"v3".into()}},files:vec![]};
    for c in [&a,&b]{let attempt=begin(&project,&rev,c).unwrap();finish(&attempt,review(c)).unwrap();}
    let original=load(&project,&rev,&b).unwrap().snapshot_id;
    assert!(begin_group(&project,&rev,std::slice::from_ref(&a)).is_err());
    assert!(!load(&project,&rev,&b).unwrap().stale);
    let attempts=begin_group(&project,&rev,&[a.clone(),b.clone()]).unwrap();
    finish(&attempts[0],review(&a)).unwrap();fail(&attempts[1]).unwrap();
    assert!(!load(&project,&rev,&a).unwrap().stale);
    let retained=load(&project,&rev,&b).unwrap();assert!(retained.stale);assert_eq!(retained.snapshot_id,original);assert!(retained.snapshot.is_some());
}
