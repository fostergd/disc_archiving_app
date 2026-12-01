//! Local catalog of planned assignments. Import is not evidence of a physical burn.
use anyhow::{bail,Context,Result};
use rusqlite::{Connection,OpenFlags,OptionalExtension,params};
use serde::Serialize;
use std::path::Path;
use crate::project::Project;

const SCHEMA:&str=r#"
CREATE TABLE projects(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE discs(project_id INTEGER NOT NULL REFERENCES projects(id), number INTEGER NOT NULL,
 label TEXT NOT NULL, capacity INTEGER NOT NULL, estimated_used INTEGER NOT NULL, locked INTEGER NOT NULL,
 PRIMARY KEY(project_id,number));
CREATE TABLE files(project_id INTEGER NOT NULL REFERENCES projects(id), archive TEXT NOT NULL,
 source TEXT NOT NULL, bytes INTEGER NOT NULL, sha256 TEXT, disc_number INTEGER,
 PRIMARY KEY(project_id,archive), FOREIGN KEY(project_id,disc_number) REFERENCES discs(project_id,number));
CREATE INDEX files_hash ON files(sha256);
CREATE TABLE IF NOT EXISTS verified_discs(project_id INTEGER NOT NULL, disc_number INTEGER NOT NULL,
 manifest TEXT NOT NULL, image_sha256 TEXT NOT NULL, recorder TEXT NOT NULL, verified_at TEXT NOT NULL,
 journal_path TEXT NOT NULL, attempt_id INTEGER NOT NULL,
 PRIMARY KEY(project_id,disc_number), FOREIGN KEY(project_id,disc_number) REFERENCES discs(project_id,number));
PRAGMA user_version=2;
"#;
const APP_ID:i64=0x44415343;
pub struct Catalog {conn:Connection}
#[derive(Debug,Serialize)]
pub struct Match {
    pub project_id:i64,pub project:String,pub archive:String,pub source:String,pub bytes:i64,
    pub sha256:Option<String>,pub disc_number:Option<i64>,pub disc_label:Option<String>,
    pub status:String,pub verified_at:Option<String>,
}
#[derive(Debug,Serialize)]
pub struct ProjectRow{pub id:i64,pub name:String,pub files:i64,pub discs:i64}
impl Catalog{
    pub fn create(path:&Path)->Result<Self>{
        // Reserve a new pathname. Never initialize an unrelated existing database.
        std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut conn=Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        let tx=conn.transaction()?;
        tx.pragma_update(None,"application_id",APP_ID)?;
        tx.execute_batch(SCHEMA)?;
        tx.commit()?;
        Ok(Self{conn})
    }
    pub fn open(path:&Path,writable:bool)->Result<Self>{
        let conn=Connection::open_with_flags(path,if writable{OpenFlags::SQLITE_OPEN_READ_WRITE}else{OpenFlags::SQLITE_OPEN_READ_ONLY})?;
        let app:i64=conn.pragma_query_value(None,"application_id",|r|r.get(0))?;
        let version:i64=conn.pragma_query_value(None,"user_version",|r|r.get(0))?;
        if app!=APP_ID||!(1..=2).contains(&version){bail!("Not a supported Disc Archive Studio catalog");}
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        if writable && version==1 { conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS verified_discs(project_id INTEGER NOT NULL, disc_number INTEGER NOT NULL,
 manifest TEXT NOT NULL, image_sha256 TEXT NOT NULL, recorder TEXT NOT NULL, verified_at TEXT NOT NULL,
 journal_path TEXT NOT NULL, attempt_id INTEGER NOT NULL,
 PRIMARY KEY(project_id,disc_number), FOREIGN KEY(project_id,disc_number) REFERENCES discs(project_id,number)); PRAGMA user_version=2; COMMIT;")?; }
        Ok(Self{conn})
    }
    pub fn import(&mut self,p:&Project)->Result<i64>{
        p.validate()?;
        let plan=p.plan.as_ref().context("Project has no disc plan")?;
        let tx=self.conn.transaction()?;
        tx.execute("INSERT INTO projects(name) VALUES (?1)",[&p.name])?;
        let id=tx.last_insert_rowid();
        {
            let mut disc=tx.prepare("INSERT INTO discs VALUES (?1,?2,?3,?4,?5,?6)")?;
            let mut file=tx.prepare("INSERT INTO files VALUES (?1,?2,?3,?4,?5,?6)")?;
            for d in &plan.discs{
                let n=i64::try_from(d.number)?;
                disc.execute(params![id,n,d.label,i64::try_from(d.capacity)?,i64::try_from(d.estimated_used)?,d.locked])?;
                for f in &d.files{
                    file.execute(params![id,f.archive,f.source.to_str().context("Non-Unicode source")?,i64::try_from(f.bytes)?,f.sha256,Some(n)])?;
                }
            }
            for f in &plan.oversized{
                file.execute(params![id,f.archive,f.source.to_str().context("Non-Unicode source")?,i64::try_from(f.bytes)?,f.sha256,None::<i64>])?;
            }
        }
        tx.commit()?;Ok(id)
    }
    /// Explicitly link a successful readback to a catalog snapshot. No source access.
    /// Require pre-existing hashes: matching names and sizes alone cannot establish identity.
    pub fn link_verified(&mut self,project:i64,disc:i64,journal_path:&Path,attempt:i64)->Result<()>{
        let journal_path=journal_path.canonicalize()?;
        let journal=crate::jobs::Journal::open(&journal_path)?;
        let (manifest,hash,recorder,at)=journal.verified_evidence(attempt)?;
        if i64::try_from(manifest.number)?!=disc {bail!("Disc number mismatch");}
        let tx=self.conn.transaction()?;
        let (label,capacity):(String,i64)=tx.query_row("SELECT label,capacity FROM discs WHERE project_id=?1 AND number=?2",params![project,disc],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if label!=manifest.label||capacity!=i64::try_from(manifest.capacity)? {bail!("Disc identity mismatch");}
        {
            let mut q=tx.prepare("SELECT archive,bytes,sha256 FROM files WHERE project_id=?1 AND disc_number=?2")?;
            let rows=q.query_map(params![project,disc],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,Option<String>>(2)?)))?;
            let mut expected=std::collections::BTreeMap::new();
            for row in rows {let (name,bytes,hash)=row?;expected.insert(name,(bytes,hash));}
            if expected.len()!=manifest.files.len(){bail!("Manifest file count mismatch");}
            for f in &manifest.files {
                let (bytes,hash)=expected.remove(&f.archive).context("Manifest path mismatch")?;
                if bytes!=i64::try_from(f.bytes)?||!hash.as_deref().is_some_and(|h|h.eq_ignore_ascii_case(&f.sha256)){bail!("Manifest content identity mismatch");}
            }
        }
        tx.execute("INSERT INTO verified_discs VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",params![project,disc,serde_json::to_string(&manifest)?,hash,recorder,at,journal_path.to_str().context("Non-Unicode journal path")?,attempt])?;
        tx.commit()?;Ok(())
    }
    pub fn projects(&self)->Result<Vec<ProjectRow>>{
        let mut q=self.conn.prepare("SELECT p.id,p.name,(SELECT count(*) FROM files f WHERE f.project_id=p.id),(SELECT count(*) FROM discs d WHERE d.project_id=p.id) FROM projects p ORDER BY p.id")?;
        let rows=q.query_map([],|r|Ok(ProjectRow{id:r.get(0)?,name:r.get(1)?,files:r.get(2)?,discs:r.get(3)?}))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    // Literal substring matching (no wildcard interpretation), with bounded pages.
    // Unicode case-folding is done in Rust; SQLite NOCASE only handles ASCII.
    pub fn search(&self,term:&str,project:Option<i64>,limit:usize,offset:usize)->Result<Vec<Match>>{
        if limit==0||limit>10_000{bail!("Limit must be between 1 and 10000");}
        let needle=term.to_lowercase();
        let version:i64=self.conn.pragma_query_value(None,"user_version",|r|r.get(0))?;
        let mut q=self.conn.prepare("SELECT p.id,p.name,f.archive,f.source,f.bytes,f.sha256,f.disc_number,d.label FROM files f JOIN projects p ON p.id=f.project_id LEFT JOIN discs d ON d.project_id=f.project_id AND d.number=f.disc_number WHERE (?1 IS NULL OR p.id=?1) ORDER BY p.id,f.archive")?;
        let mut rows=q.query([project])?;
        let mut skipped=0usize;let mut result=Vec::new();
        while let Some(r)=rows.next()?{
            let archive:String=r.get(2)?;let hash:Option<String>=r.get(5)?;
            if !archive.to_lowercase().contains(&needle)&&!hash.as_ref().map(|h|h.to_lowercase().contains(&needle)).unwrap_or(false){continue;}
            if skipped<offset{skipped+=1;continue;}
            let number:Option<i64>=r.get(6)?;
            let verified_at:Option<String>=if version>=2 && number.is_some(){self.conn.query_row("SELECT verified_at FROM verified_discs WHERE project_id=?1 AND disc_number=?2",params![r.get::<_,i64>(0)?,number],|r|r.get(0)).optional()?}else{None};
            result.push(Match{project_id:r.get(0)?,project:r.get(1)?,archive,source:r.get(3)?,bytes:r.get(4)?,sha256:hash,disc_number:number,disc_label:r.get(7)?,status:if verified_at.is_some(){"content_verified_at_import"}else if number.is_some(){"planned"}else{"unassigned"}.into(),verified_at});
            if result.len()==limit{break;}
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::{Entry,plan_mixed};
    #[test] fn catalog_roundtrip_and_search(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("archive.sqlite");
        let mut p=Project::default();p.name="Video collection".into();p.capacities=vec![50000];p.reserve=0;
        let files=vec![Entry{source:"unavailable/one".into(),archive:"Media/Épisode 2%_.mkv".into(),bytes:20000,sha256:None},Entry{source:"unavailable/two".into(),archive:"Media/Large.mkv".into(),bytes:100000,sha256:None}];
        p.plan=Some(plan_mixed(&files,&p.capacities,p.reserve,p.strategy).unwrap());
        let mut db=Catalog::create(&path).unwrap();let id=db.import(&p).unwrap();drop(db);
        assert!(Catalog::create(&path).is_err());
        let db=Catalog::open(&path,false).unwrap();
        let rows=db.search("épisode",Some(id),10,0).unwrap();assert_eq!(rows.len(),1);assert_eq!(rows[0].status,"planned");assert!(rows[0].verified_at.is_none());
        assert_eq!(db.search("%_",None,10,0).unwrap().len(),1);
        assert_eq!(db.search("Large",None,10,0).unwrap()[0].status,"unassigned");
        assert_eq!(db.search("",None,1,1).unwrap().len(),1);
        assert_eq!(db.projects().unwrap()[0].files,2);
    }
    #[test]fn rejects_foreign_database_and_rolls_back(){
        let dir=tempfile::tempdir().unwrap();let foreign=dir.path().join("foreign.sqlite");
        drop(Connection::open(&foreign).unwrap());assert!(Catalog::open(&foreign,true).is_err());
        let path=dir.path().join("archive.sqlite");let mut db=Catalog::create(&path).unwrap();
        let mut p=Project::default();p.capacities=vec![u64::MAX];p.reserve=0;
        let f=Entry{source:"a".into(),archive:"a".into(),bytes:1,sha256:None};
        p.plan=Some(plan_mixed(&[f],&p.capacities,0,p.strategy).unwrap());
        assert!(db.import(&p).is_err());assert!(db.projects().unwrap().is_empty());
    }
}

#[cfg(test)]
#[test]
fn explicit_verified_link_requires_exact_hashed_snapshot(){
    use crate::{Entry,plan_mixed};
    let t=tempfile::tempdir().unwrap();
    let jp=t.path().join("jobs.sqlite");
    let j=crate::jobs::Journal::create(&jp).unwrap();
    let h="a".repeat(64);
    let mut p=Project::default();p.capacities=vec![50000];p.reserve=0;
    p.plan=Some(plan_mixed(&[Entry{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:Some(h.clone())}],&p.capacities,0,p.strategy).unwrap());
    let disc=&p.plan.as_ref().unwrap().discs[0];
    let a=j.begin("A",Path::new("image.iso"),&h,disc.number,&disc.label).unwrap();
    let manifest=crate::image::PreparedDisc{number:disc.number,label:disc.label.clone(),capacity:disc.capacity,reserve:0,estimated_used:disc.estimated_used,files:vec![crate::image::PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:h.clone()}]};
    j.bind_manifest(a,&manifest).unwrap();j.finish(a,true,"synthetic").unwrap();
    let mut db=Catalog::create(&t.path().join("catalog.sqlite")).unwrap();
    let id=db.import(&p).unwrap();let n=i64::try_from(disc.number).unwrap();
    assert!(db.link_verified(id,n,&jp,a).is_err());
    j.record_readback(a,"B",true,"synthetic").unwrap();
    assert!(db.link_verified(id,n+1,&jp,a).is_err());
    db.link_verified(id,n,&jp,a).unwrap();
    let rows=db.search("",Some(id),10,0).unwrap();assert_eq!(rows[0].status,"content_verified_at_import");assert!(rows[0].verified_at.as_ref().is_some_and(|s|!s.is_empty()));
    assert!(db.link_verified(id,n,&jp,a).is_err());
    let mut wrong=p.clone();wrong.plan.as_mut().unwrap().discs[0].files[0].sha256=Some("b".repeat(64));
    let other=db.import(&wrong).unwrap();assert!(db.link_verified(other,n,&jp,a).is_err());
    j.record_readback(a,"B",false,"synthetic mismatch").unwrap();
    assert!(db.link_verified(other,n,&jp,a).is_err());
}

// A separate, rebuildable per-journal catalog. The journal remains the
// authoritative record. Never initialize or replace an unrelated catalog.
const RECORDED_APP_ID:i64=0x44415352;
#[derive(Debug)]
pub struct RecordedSummary{
    pub path:std::path::PathBuf,pub attempts:usize,pub files:usize,pub missing_manifests:usize,
}
#[derive(Debug)]
pub struct RecordedFile{
    pub attempt:i64,pub disc:String,pub archive:String,pub bytes:i64,pub sha256:String,
    pub write_state:String,pub verification:Option<String>,pub reconciled:bool,
}
fn recorded_path(link:&crate::jobs::Link)->Result<std::path::PathBuf>{
    link.validate()?;
    let mut name=link.path.file_name().context("Invalid journal filename")?.to_os_string();
    name.push(".recorded.sqlite.dac");
    Ok(link.path.with_file_name(name))
}
fn recorded_connection(path:&Path,link:&crate::jobs::Link,writable:bool)->Result<Connection>{
    let flags=if writable{OpenFlags::SQLITE_OPEN_READ_WRITE}else{OpenFlags::SQLITE_OPEN_READ_ONLY};
    let conn=Connection::open_with_flags(path,flags)?;
    let app:i64=conn.pragma_query_value(None,"application_id",|r|r.get(0))?;
    let version:i64=conn.pragma_query_value(None,"user_version",|r|r.get(0))?;
    if app!=RECORDED_APP_ID||version!=1{bail!("Not a managed recording catalog; existing file preserved");}
    let owner:String=conn.query_row("SELECT identity FROM owner WHERE singleton=1",[],|r|r.get(0))?;
    if owner!=link.identity{bail!("Recording catalog journal identity mismatch; existing file preserved");}
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    Ok(conn)
}
fn create_recorded(path:&Path,link:&crate::jobs::Link)->Result<()>{
    let parent=path.parent().context("Missing catalog parent")?;
    let temp=tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut conn=Connection::open_with_flags(temp.path(),OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx=conn.transaction()?;
        tx.pragma_update(None,"application_id",RECORDED_APP_ID)?;
        tx.execute_batch("PRAGMA user_version=1;
            CREATE TABLE owner(singleton INTEGER PRIMARY KEY CHECK(singleton=1),identity TEXT NOT NULL);
            CREATE TABLE attempts(id INTEGER PRIMARY KEY,disc TEXT NOT NULL,number INTEGER NOT NULL,
                image_sha256 TEXT NOT NULL,write_state TEXT NOT NULL,verification TEXT,reconciled INTEGER NOT NULL,
                manifest_available INTEGER NOT NULL,recorder TEXT NOT NULL,finished TEXT);
            CREATE TABLE files(attempt INTEGER NOT NULL REFERENCES attempts(id),archive TEXT NOT NULL,
                source TEXT NOT NULL,bytes INTEGER NOT NULL,sha256 TEXT NOT NULL,PRIMARY KEY(attempt,archive));
            CREATE INDEX recorded_hash ON files(sha256);")?;
        tx.execute("INSERT INTO owner VALUES(1,?1)",[&link.identity])?;
        tx.commit()?;
    }
    temp.as_file().sync_all()?;
    // A competing creation is acceptable only if the existing database
    // subsequently validates against this journal identity.
    match temp.persist_noclobber(path){
        Ok(_)=>Ok(()),
        Err(e) if e.error.kind()==std::io::ErrorKind::AlreadyExists=>Ok(()),
        Err(e)=>Err(e.error.into()),
    }
}
/// Refresh from live, bound journal evidence, without reading source, image
/// or physical media. The transaction replaces only this derived projection.
pub fn refresh_recorded(link:&crate::jobs::Link)->Result<RecordedSummary>{
    let path=recorded_path(link)?;
    // Validate the original journal before creating anything.
    let journal=link.open()?;
    match std::fs::symlink_metadata(&path){
        Ok(meta)=>{if !meta.is_file()||crate::redirected(&meta){bail!("Managed catalog must be a regular file");}},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>create_recorded(&path,link)?,
        Err(e)=>return Err(e.into()),
    }
    let mut conn=recorded_connection(&path,link,true)?;
    // Serialize refreshes before taking a fresh journal snapshot, avoiding
    // stale in-memory snapshots replacing a newer projection.
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let snapshot=journal.snapshot(&link.path)?;
    if &snapshot.link!=link{bail!("Journal link changed during refresh");}
    tx.execute_batch("DELETE FROM files; DELETE FROM attempts;")?;
    let mut files=0usize;
    let mut missing=0usize;
    {
        let mut attempt=tx.prepare("INSERT INTO attempts VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?;
        let mut file=tx.prepare("INSERT INTO files VALUES (?1,?2,?3,?4,?5)")?;
        for record in &snapshot.records{
            let job=&record.job;
            let available=record.manifest.is_some();
            attempt.execute(params![job.id,job.label,job.disc_number,job.sha256,job.state,
                job.verification_status,job.reconciliation.is_some(),available,job.recorder,job.finished])?;
            if let Some(m)=&record.manifest{
                if i64::try_from(m.number)?!=job.disc_number||m.label!=job.label{bail!("Journal manifest identity mismatch");}
                for f in &m.files{
                    file.execute(params![job.id,f.archive,f.source.to_str().context("Non-Unicode source")?,i64::try_from(f.bytes)?,f.sha256])?;
                    files+=1;
                }
            }else{missing+=1;}
        }
    }
    tx.commit()?;
    Ok(RecordedSummary{path,attempts:snapshot.records.len(),files,missing_manifests:missing})
}
/// Search historical journal-derived assignments. Failed, unknown and
/// reconciled attempts are retained, never promoted to verified.
pub fn search_recorded(link:&crate::jobs::Link,term:&str,limit:usize,offset:usize)->Result<Vec<RecordedFile>>{
    if limit==0||limit>10000{bail!("Limit must be between 1 and 10000");}
    // Refresh before searching; a missing or mismatched journal must not
    // silently expose a stale projection as current history.
    let summary=refresh_recorded(link)?;
    let conn=recorded_connection(&summary.path,link,false)?;
    let mut q=conn.prepare("SELECT a.id,a.disc,f.archive,f.bytes,f.sha256,a.write_state,a.verification,a.reconciled
        FROM files f JOIN attempts a ON a.id=f.attempt ORDER BY a.id,f.archive")?;
    let mut rows=q.query([])?;
    let needle=term.to_lowercase();
    let mut result=Vec::new();let mut skipped=0usize;
    while let Some(r)=rows.next()?{
        let archive:String=r.get(2)?;let hash:String=r.get(4)?;
        if !archive.to_lowercase().contains(&needle)&&!hash.to_lowercase().contains(&needle){continue;}
        if skipped<offset{skipped+=1;continue;}
        result.push(RecordedFile{attempt:r.get(0)?,disc:r.get(1)?,archive,bytes:r.get(3)?,sha256:hash,
            write_state:r.get(5)?,verification:r.get(6)?,reconciled:r.get(7)?});
        if result.len()==limit{break;}
    }
    Ok(result)
}
#[cfg(test)]
#[test]fn recorded_catalog_recovers_failed_readback_and_refreshes_idempotently(){
    let t=tempfile::tempdir().unwrap();let jp=t.path().join("jobs.sqlite.daj");
    let j=crate::jobs::Journal::create(&jp).unwrap();
    let h="a".repeat(64);
    let m=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,reserve:0,estimated_used:2048,
        files:vec![crate::image::PreparedFile{source:"unavailable".into(),archive:"file.bin".into(),bytes:1,sha256:h.clone()}]};
    let a=j.begin_bound("A",Path::new("missing.iso"),&h,&m).unwrap();
    j.finish(a,true,"synthetic").unwrap();
    j.record_readback(a,"A",false,"synthetic mismatch").unwrap();
    let link=j.snapshot(&jp).unwrap().link;
    let first=refresh_recorded(&link).unwrap();
    assert_eq!((first.attempts,first.files,first.missing_manifests),(1,1,0));
    let rows=search_recorded(&link,"FILE",10,0).unwrap();
    assert_eq!(rows.len(),1);assert_eq!(rows[0].write_state,"written_unverified");
    assert_eq!(rows[0].verification.as_deref(),Some("verification_failed"));
    assert!(j.check_overlap(&m).is_err());
    j.record_readback(a,"A",true,"synthetic pass").unwrap();
    assert_eq!(search_recorded(&link,"",10,0).unwrap()[0].verification.as_deref(),Some("content_verified"));
    j.record_readback(a,"A",false,"synthetic later failure").unwrap();
    assert_eq!(search_recorded(&link,"",10,0).unwrap()[0].verification.as_deref(),Some("verification_failed"));
    assert_eq!(refresh_recorded(&link).unwrap().files,1);
    // Legacy attempt without a manifest is counted, not fabricated.
    j.begin("B",Path::new("missing.iso"),&h,2,"DISC_002").unwrap();
    assert_eq!(refresh_recorded(&link).unwrap().missing_manifests,1);
}
#[cfg(test)]
#[test]fn recorded_catalog_never_replaces_foreign_file(){
    let t=tempfile::tempdir().unwrap();let jp=t.path().join("jobs.sqlite.daj");
    let j=crate::jobs::Journal::create(&jp).unwrap();let link=j.snapshot(&jp).unwrap().link;
    let path=recorded_path(&link).unwrap();
    std::fs::write(&path,b"keep this file").unwrap();
    assert!(refresh_recorded(&link).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),b"keep this file");
}

// Project-owned, rebuildable catalog of the saved plan. Keep it separate
// from the immutable recording evidence and manually imported snapshots.
const PLANNED_APP_ID:i64=0x44415350;
#[derive(Debug)]
pub struct PlannedSummary{
    pub path:std::path::PathBuf,pub revision:String,pub files:usize,pub discs:usize,
}
#[derive(Debug)]
pub struct PlannedFile{
    pub archive:String,pub bytes:i64,pub sha256:Option<String>,pub disc:Option<String>,
}
fn planned_path(project:&Path)->Result<std::path::PathBuf>{
    let mut name=project.file_name().context("Invalid project filename")?.to_os_string();
    name.push(".planned.sqlite.dac");
    Ok(project.with_file_name(name))
}
fn open_planned(path:&Path,project:&Path)->Result<Connection>{
    let owner=project.to_str().context("Non-Unicode project path")?;
    match std::fs::symlink_metadata(path){
        Ok(meta)=>{if !meta.is_file()||crate::redirected(&meta){bail!("Managed planned catalog must be a regular file");}},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
            let temp=tempfile::NamedTempFile::new_in(path.parent().context("Missing catalog parent")?)?;
            {
                let mut conn=Connection::open_with_flags(temp.path(),OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                let tx=conn.transaction()?;
                tx.pragma_update(None,"application_id",PLANNED_APP_ID)?;
                tx.execute_batch("PRAGMA user_version=1;
                    CREATE TABLE owner(singleton INTEGER PRIMARY KEY CHECK(singleton=1),path TEXT NOT NULL,revision TEXT);
                    CREATE TABLE assignments(archive TEXT PRIMARY KEY,source TEXT NOT NULL,bytes INTEGER NOT NULL,sha256 TEXT,disc TEXT);
                    CREATE INDEX planned_hash ON assignments(sha256);")?;
                tx.execute("INSERT INTO owner VALUES(1,?1,NULL)",[owner])?;
                tx.commit()?;
            }
            temp.as_file().sync_all()?;
            match temp.persist_noclobber(path){
                Ok(_)=>{},
                Err(e) if e.error.kind()==std::io::ErrorKind::AlreadyExists=>{},
                Err(e)=>return Err(e.error.into()),
            }
        },
        Err(e)=>return Err(e.into()),
    }
    let conn=Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let app:i64=conn.pragma_query_value(None,"application_id",|r|r.get(0))?;
    let version:i64=conn.pragma_query_value(None,"user_version",|r|r.get(0))?;
    if app!=PLANNED_APP_ID||version!=1{bail!("Not a managed planned catalog; existing file preserved");}
    let saved:String=conn.query_row("SELECT path FROM owner WHERE singleton=1",[],|r|r.get(0))?;
    if saved!=owner{bail!("Planned catalog belongs to another project; existing file preserved");}
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}
fn sync_planned(conn:&mut Connection,project:&Path,path:&Path,expected:&str)->Result<PlannedSummary>{
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (p,revision)=crate::project::load_revision(project)?;
    if revision!=expected{bail!("Saved project revision changed; reopen before refreshing catalog");}
    let old:Option<String>=tx.query_row("SELECT revision FROM owner WHERE singleton=1",[],|r|r.get(0))?;
    let discs=p.plan.as_ref().map_or(0,|p|p.discs.len());
    if old.as_deref()!=Some(revision.as_str()){
        tx.execute("DELETE FROM assignments",[])?;
        if let Some(plan)=&p.plan{
            let mut insert=tx.prepare("INSERT INTO assignments VALUES (?1,?2,?3,?4,?5)")?;
            for d in &plan.discs{
                for f in &d.files{
                    insert.execute(params![f.archive,f.source.to_str().context("Non-Unicode source")?,i64::try_from(f.bytes)?,f.sha256,Some(&d.label)])?;
                }
            }
            for f in &plan.oversized{
                insert.execute(params![f.archive,f.source.to_str().context("Non-Unicode source")?,i64::try_from(f.bytes)?,f.sha256,None::<String>])?;
            }
        }
        tx.execute("UPDATE owner SET revision=?1 WHERE singleton=1",[&revision])?;
    }
    let files:i64=tx.query_row("SELECT count(*) FROM assignments",[],|r|r.get(0))?;
    // A project update after this point is not blocked by the derived
    // database. The stored revision identifies the snapshot exactly.
    tx.commit()?;
    Ok(PlannedSummary{path:path.to_path_buf(),revision,files:usize::try_from(files)?,discs})
}
pub fn refresh_planned(project:&Path,expected:&str)->Result<PlannedSummary>{
    let project=project.canonicalize()?;
    let path=planned_path(&project)?;
    let mut conn=open_planned(&path,&project)?;
    sync_planned(&mut conn,&project,&path,expected)
}
pub fn search_planned(project:&Path,expected:&str,term:&str,limit:usize,offset:usize)->Result<Vec<PlannedFile>>{
    if limit==0||limit>10000{bail!("Limit must be between 1 and 10000");}
    let project=project.canonicalize()?;
    let path=planned_path(&project)?;
    let mut conn=open_planned(&path,&project)?;
    sync_planned(&mut conn,&project,&path,expected)?;
    let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let revision:Option<String>=tx.query_row("SELECT revision FROM owner WHERE singleton=1",[],|r|r.get(0))?;
    if revision.as_deref()!=Some(expected){bail!("Catalog revision changed; refresh the project");}
    let mut q=tx.prepare("SELECT archive,bytes,sha256,disc FROM assignments ORDER BY archive")?;
    let mut rows=q.query([])?;
    let needle=term.to_lowercase();
    let mut result=Vec::new();let mut skipped=0usize;
    while let Some(r)=rows.next()?{
        let archive:String=r.get(0)?;let sha256:Option<String>=r.get(2)?;
        if !archive.to_lowercase().contains(&needle)&&!sha256.as_ref().is_some_and(|h|h.to_lowercase().contains(&needle)){continue;}
        if skipped<offset{skipped+=1;continue;}
        result.push(PlannedFile{archive,bytes:r.get(1)?,sha256,disc:r.get(3)?});
        if result.len()==limit{break;}
    }
    Ok(result)
}
#[cfg(test)]
#[test]fn managed_planned_catalog_updates_saved_revision_without_source_access(){
    let t=tempfile::tempdir().unwrap();let path=t.path().join("archive.json.das");
    let mut p=Project::default();p.capacities=vec![50000];p.reserve=0;
    let token=crate::project::save_new_revision(&path,&p).unwrap();
    let first=refresh_planned(&path,&token).unwrap();
    assert_eq!(first.files,0);
    let f=crate::Entry{source:"unavailable".into(),archive:"Media/Épisode.bin".into(),bytes:100,sha256:None};
    p.plan=Some(crate::plan_mixed(&[f],&p.capacities,0,p.strategy).unwrap());
    let next=crate::project::save_revision(&path,&token,&p).unwrap();
    assert!(refresh_planned(&path,&token).is_err());
    let rows=search_planned(&path,&next,"épisode",10,0).unwrap();
    assert_eq!(rows.len(),1);assert!(rows[0].disc.is_some());assert!(rows[0].sha256.is_none());
    assert_eq!(refresh_planned(&path,&next).unwrap().files,1);
    p.plan=None;
    let cleared=crate::project::save_revision(&path,&next,&p).unwrap();
    assert!(search_planned(&path,&cleared,"",10,0).unwrap().is_empty());
}
#[cfg(test)]
#[test]fn managed_planned_catalog_preserves_foreign_file(){
    let t=tempfile::tempdir().unwrap();let path=t.path().join("archive.json.das");
    let revision=crate::project::save_new_revision(&path,&Project::default()).unwrap();
    let catalog=planned_path(&path.canonicalize().unwrap()).unwrap();
    std::fs::write(&catalog,b"retain").unwrap();
    assert!(refresh_planned(&path,&revision).is_err());
    assert_eq!(std::fs::read(catalog).unwrap(),b"retain");
}
