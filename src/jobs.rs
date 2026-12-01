//! Durable per-attempt journal. An unfinished attempt is never retried automatically.
use anyhow::{bail,Context,Result};
use rusqlite::{Connection,OpenFlags,params};
use serde::Serialize;
use std::path::Path;
const APP_ID:i64=0x4441534a;
pub struct Journal{db:Connection}
// Process-lifetime lock using a named, persistent file and OS advisory locking.
// Never remove the lock file: removal would allow two independent lock identities.
pub(crate) struct RecorderGuard{_file:std::fs::File}
impl RecorderGuard{
    pub(crate) fn acquire(id:&str)->Result<Self>{
        let root=std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is required for recorder coordination")?;
        Self::acquire_in(Path::new(&root).join("DiscArchiveStudio").join("recorder-locks").as_path(),id)
    }
    fn acquire_in(root:&Path,id:&str)->Result<Self>{
        use sha2::{Digest,Sha256};
        if id.trim().is_empty(){bail!("Empty recorder identity");}
        std::fs::create_dir_all(root)?;
        let name=format!("{:x}.lock",Sha256::digest(id.to_lowercase().as_bytes()));
        let file=std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join(name))?;
        file.try_lock().map_err(|e|anyhow::anyhow!("Recorder operation already active or lock unavailable: {e:?}"))?;
        Ok(Self{_file:file})
    }
}
#[derive(Debug,Clone,Serialize)]
pub struct QuickCheck{pub passed:bool,pub recorder:String,pub detail:String,pub at:String}
#[derive(Debug,Clone,Serialize)]
pub struct Job{
    pub id:i64,pub recorder:String,pub image:String,pub sha256:String,pub disc_number:i64,
    pub label:String,pub state:String,pub detail:String,pub started:String,pub finished:Option<String>,pub reconciliation:Option<String>,pub reconciled_at:Option<String>,pub verification_status:Option<String>,pub quick_check:Option<QuickCheck>,
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,serde::Deserialize)]
pub struct Link{pub path:std::path::PathBuf,pub identity:String}
#[derive(Debug,Clone)]
pub struct ArchiveRecord{pub job:Job,pub manifest:Option<crate::image::PreparedDisc>}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum PlannedStatus{Pending,Written,Verified,ReadbackFailed,Blocked,Unavailable}
impl PlannedStatus{
    pub fn label(self)->&'static str{match self{Self::Pending=>"Pending",Self::Written=>"Written - verify",Self::Verified=>"Historically verified",Self::ReadbackFailed=>"Readback failed",Self::Blocked=>"History conflict / inspect",Self::Unavailable=>"History unavailable"}}
    pub fn pending(self)->bool{self==Self::Pending}
}
// Only matching manifests qualify for completed status; any overlapping
// unmatched or unresolved attempt blocks preparation instead of hiding files.
pub fn planned_status(d:&crate::Disc,reserve:u64,records:&[ArchiveRecord],unavailable:bool)->PlannedStatus{
    if unavailable{return PlannedStatus::Unavailable;}
    let mut status=PlannedStatus::Pending;
    let paths:std::collections::HashSet<_>=d.files.iter().map(|f|f.archive.to_lowercase()).collect();
    let sources:std::collections::HashSet<_>=d.files.iter().map(|f|f.source.to_string_lossy().to_lowercase()).collect();
    for record in records{
        let job=&record.job;
        if job.state!="written_unverified"&&job.reconciliation.is_some(){continue;}
        let Some(m)=&record.manifest else{return PlannedStatus::Blocked;};
        if job.state=="written_unverified"&&crate::image::matches_planned_disc(d,reserve,m){
            if status!=PlannedStatus::Pending{return PlannedStatus::Blocked;}
            status=match job.verification_status.as_deref(){Some("content_verified")=>PlannedStatus::Verified,Some("verification_failed")=>PlannedStatus::ReadbackFailed,_=>PlannedStatus::Written};
        }else if m.number==d.number||m.label.eq_ignore_ascii_case(&d.label)||m.files.iter().any(|f|paths.contains(&f.archive.to_lowercase())||sources.contains(&f.source.to_string_lossy().to_lowercase())){
            return PlannedStatus::Blocked;
        }
    }
    status
}
#[derive(Debug)]
pub struct Snapshot{pub link:Link,pub records:Vec<ArchiveRecord>}
impl Snapshot{
    pub fn jobs(&self)->Vec<Job>{self.records.iter().map(|r|r.job.clone()).collect()}
}
impl Link{
    pub fn validate(&self)->Result<()>{
        if !self.path.is_absolute()||self.identity.len()!=32||!self.identity.bytes().all(|b|b.is_ascii_hexdigit()){
            bail!("Invalid project journal link");
        }
        Ok(())
    }
    pub fn open(&self)->Result<Journal>{
        self.validate()?;
        let j=Journal::open(&self.path)?;
        if j.identity()?!=self.identity{bail!("Linked journal identity mismatch; restore the original journal");}
        Ok(j)
    }
    pub fn snapshot(&self)->Result<Snapshot>{self.open()?.snapshot(&self.path)}
}
pub fn overlap(a:&crate::image::PreparedDisc,b:&crate::image::PreparedDisc)->Option<String>{
    let paths:std::collections::HashSet<_>=a.files.iter().map(|f|f.archive.to_lowercase()).collect();
    let sources:std::collections::HashSet<_>=a.files.iter().map(|f|f.source.to_string_lossy().to_lowercase()).collect();
    b.files.iter().find(|f|paths.contains(&f.archive.to_lowercase())||sources.contains(&f.source.to_string_lossy().to_lowercase())).map(|f|f.archive.clone())
}
impl Journal{
    // Stable identity survives reopening and copying the journal as a backup.
    // Keep schema version compatible with previous readers.
    fn identity(&self)->Result<String>{
        self.db.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS journal_identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), token TEXT NOT NULL); INSERT OR IGNORE INTO journal_identity VALUES (1,lower(hex(randomblob(16)))); COMMIT;")?;
        Ok(self.db.query_row("SELECT token FROM journal_identity WHERE singleton=1",[],|r|r.get(0))?)
    }
    pub fn snapshot(&self,path:&Path)->Result<Snapshot>{
        let link=Link{path:path.canonicalize()?,identity:self.identity()?};link.validate()?;
        // Hold a consistent SQLite read snapshot for job states and manifests.
        let tx=rusqlite::Transaction::new_unchecked(&self.db,rusqlite::TransactionBehavior::Deferred)?;
        let mut records=Vec::new();
        let mut q=tx.prepare("SELECT json FROM manifests WHERE attempt_id=?1")?;
        for job in self.list()?{
            let manifest=match q.query_row([job.id],|r|r.get::<_,String>(0)){
                Ok(json)=>{let m=serde_json::from_str(&json)?;crate::image::validate_manifest(&m)?;Some(m)}
                Err(rusqlite::Error::QueryReturnedNoRows)=>None,
                Err(e)=>return Err(e.into()),
            };
            records.push(ArchiveRecord{job,manifest});
        }
        drop(q);
        tx.commit()?;
        Ok(Snapshot{link,records})
    }
    // Check the live journal, not a stale GUI list. Written and unreconciled
    // attempts block duplicate archive paths or source paths regardless of
    // disc number, recorder, latest readback result or filename casing.
    pub fn check_overlap(&self,manifest:&crate::image::PreparedDisc)->Result<()>{
        crate::image::validate_manifest(manifest)?;
        let mut q=self.db.prepare("SELECT a.id,a.label,m.json FROM attempts a LEFT JOIN manifests m ON m.attempt_id=a.id WHERE a.state='written_unverified' OR (a.state IN ('in_progress','outcome_unknown') AND NOT EXISTS(SELECT 1 FROM reconciliations r WHERE r.attempt_id=a.id))")?;
        let mut rows=q.query([])?;
        while let Some(row)=rows.next()?{
            let id:i64=row.get(0)?;let label:String=row.get(1)?;let json:Option<String>=row.get(2)?;
            let json=json.context(format!("Attempt #{id} ({label}) has no bound manifest; inspect journal before continuing"))?;
            let prior:crate::image::PreparedDisc=serde_json::from_str(&json)?;
            crate::image::validate_manifest(&prior)?;
            if let Some(path)=overlap(&prior,manifest){bail!("Already written or unresolved: {path} in attempt #{id} ({label}); review the project disc history");}
            if prior.number==manifest.number||prior.label.eq_ignore_ascii_case(&manifest.label){bail!("Disc number or label already used by attempt #{id} ({label}); review project disc history");}
        }
        Ok(())
    }
    pub(crate) fn begin_bound(&self,recorder:&str,image:&Path,sha256:&str,manifest:&crate::image::PreparedDisc)->Result<i64>{
        let tx=rusqlite::Transaction::new_unchecked(&self.db,rusqlite::TransactionBehavior::Immediate)?;
        self.check_overlap(manifest)?;
        let id=self.begin(recorder,image,sha256,manifest.number,&manifest.label)?;
        self.bind_manifest(id,manifest)?;
        tx.commit()?;Ok(id)
    }
    pub fn create(path:&Path)->Result<Self>{
        std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        let db=Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; BEGIN IMMEDIATE;
        PRAGMA application_id=1145131850; PRAGMA user_version=3;
        CREATE TABLE attempts(id INTEGER PRIMARY KEY, recorder TEXT NOT NULL,image TEXT NOT NULL,
          sha256 TEXT NOT NULL,disc_number INTEGER NOT NULL,label TEXT NOT NULL,state TEXT NOT NULL
          CHECK(state IN ('in_progress','written_unverified','outcome_unknown')),
          detail TEXT NOT NULL,started TEXT NOT NULL,finished TEXT);
        CREATE INDEX recorder_history ON attempts(recorder);
        CREATE TABLE reconciliations(attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id), note TEXT NOT NULL, at TEXT NOT NULL);
        CREATE TRIGGER block_unresolved BEFORE INSERT ON attempts WHEN EXISTS(SELECT 1 FROM attempts a WHERE a.recorder=NEW.recorder COLLATE NOCASE AND a.state IN ('in_progress','outcome_unknown') AND NOT EXISTS(SELECT 1 FROM reconciliations r WHERE r.attempt_id=a.id)) BEGIN SELECT RAISE(ABORT,'Unresolved recorder attempt'); END;
        CREATE TABLE IF NOT EXISTS manifests(attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id), json TEXT NOT NULL); CREATE TABLE IF NOT EXISTS readbacks(id INTEGER PRIMARY KEY, attempt_id INTEGER NOT NULL REFERENCES attempts(id), recorder TEXT NOT NULL, passed INTEGER NOT NULL CHECK(passed IN (0,1)), detail TEXT NOT NULL, at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS structure_checks(id INTEGER PRIMARY KEY,attempt_id INTEGER NOT NULL REFERENCES attempts(id),recorder TEXT NOT NULL,passed INTEGER NOT NULL CHECK(passed IN (0,1)),detail TEXT NOT NULL,at TEXT NOT NULL);
        COMMIT;")?;
        Ok(Self{db})
    }
    pub fn open(path:&Path)->Result<Self>{
        let db=Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let app:i64=db.pragma_query_value(None,"application_id",|r|r.get(0))?;
        let version:i64=db.pragma_query_value(None,"user_version",|r|r.get(0))?;
        if app!=APP_ID||!(1..=3).contains(&version){bail!("Not a supported burn journal");}
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        if version==1{db.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS reconciliations(attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id), note TEXT NOT NULL, at TEXT NOT NULL); DROP INDEX IF EXISTS one_active_recorder; CREATE INDEX IF NOT EXISTS recorder_history ON attempts(recorder); CREATE TRIGGER IF NOT EXISTS block_unresolved BEFORE INSERT ON attempts WHEN EXISTS(SELECT 1 FROM attempts a WHERE a.recorder=NEW.recorder COLLATE NOCASE AND a.state IN ('in_progress','outcome_unknown') AND NOT EXISTS(SELECT 1 FROM reconciliations r WHERE r.attempt_id=a.id)) BEGIN SELECT RAISE(ABORT,'Unresolved recorder attempt'); END; PRAGMA user_version=2; COMMIT;")?;}
        if version<3{db.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS manifests(attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id), json TEXT NOT NULL); CREATE TABLE IF NOT EXISTS readbacks(id INTEGER PRIMARY KEY, attempt_id INTEGER NOT NULL REFERENCES attempts(id), recorder TEXT NOT NULL, passed INTEGER NOT NULL CHECK(passed IN (0,1)), detail TEXT NOT NULL, at TEXT NOT NULL); PRAGMA user_version=3; COMMIT;")?;}
        // Additive schema extension: older version-3 readers remain usable.
        db.execute_batch("CREATE TABLE IF NOT EXISTS structure_checks(id INTEGER PRIMARY KEY,attempt_id INTEGER NOT NULL REFERENCES attempts(id),recorder TEXT NOT NULL,passed INTEGER NOT NULL CHECK(passed IN (0,1)),detail TEXT NOT NULL,at TEXT NOT NULL);")?;
        Ok(Self{db})
    }
    pub fn begin(&self,recorder:&str,image:&Path,sha256:&str,number:usize,label:&str)->Result<i64>{
        if recorder.trim().is_empty()||sha256.len()!=64||!sha256.bytes().all(|b|b.is_ascii_hexdigit()){bail!("Invalid job identity");}
        self.db.execute("INSERT INTO attempts(recorder,image,sha256,disc_number,label,state,detail,started) VALUES (?1,?2,?3,?4,?5,'in_progress','Outcome unknown until writer returns',strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![recorder,image.to_str().context("Non-Unicode image path")?,sha256.to_ascii_lowercase(),i64::try_from(number)?,label])?;
        Ok(self.db.last_insert_rowid())
    }
    pub(crate) fn bind_manifest(&self,id:i64,manifest:&crate::image::PreparedDisc)->Result<()>{
        crate::image::validate_manifest(manifest)?;
        if self.db.execute("INSERT INTO manifests SELECT id,?2 FROM attempts WHERE id=?1 AND state='in_progress' AND disc_number=?3 AND label=?4",params![id,serde_json::to_string(manifest)?,i64::try_from(manifest.number)?,manifest.label])?!=1{bail!("Manifest does not match attempt");}
        Ok(())
    }
    pub(crate) fn verification_manifest(&self,id:i64)->Result<crate::image::PreparedDisc>{
        let json:String=self.db.query_row("SELECT m.json FROM manifests m JOIN attempts a ON a.id=m.attempt_id WHERE a.id=?1 AND a.state='written_unverified'",[id],|r|r.get(0)).context("Attempt has no bound manifest or no successful write")?;
        Ok(serde_json::from_str(&json)?)
    }
    pub(crate) fn record_readback(&self,id:i64,recorder:&str,passed:bool,detail:&str)->Result<()>{
        if self.db.execute("INSERT INTO readbacks(attempt_id,recorder,passed,detail,at) SELECT a.id,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM attempts a JOIN manifests m ON m.attempt_id=a.id WHERE a.id=?1 AND a.state='written_unverified'",params![id,recorder,passed,detail])?!=1{bail!("Attempt is not eligible for verification");}
        Ok(())
    }
    pub(crate) fn record_structure_check(&self,id:i64,recorder:&str,passed:bool,detail:&str)->Result<()>{
        if recorder.trim().is_empty(){bail!("Recorder required");}
        if self.db.execute("INSERT INTO structure_checks(attempt_id,recorder,passed,detail,at) SELECT a.id,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM attempts a JOIN manifests m ON m.attempt_id=a.id WHERE a.id=?1 AND a.state='written_unverified'",params![id,recorder,passed,detail])?!=1{bail!("Attempt is not eligible for structure check");}
        Ok(())
    }
    pub fn finish(&self,id:i64,written:bool,detail:&str)->Result<()>{
        let state=if written{"written_unverified"}else{"outcome_unknown"};
        if self.db.execute("UPDATE attempts SET state=?1,detail=?2,finished=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?3 AND state='in_progress' AND NOT EXISTS(SELECT 1 FROM reconciliations WHERE attempt_id=?3)",params![state,detail,id])?!=1{bail!("Attempt is not in progress");}
        Ok(())
    }
    pub fn reconcile(&self,id:i64,confirmation:&str,note:&str)->Result<()>{
        if confirmation!="INSPECTED-REMOVE-MEDIA"||note.trim().is_empty(){bail!("Explicit inspection confirmation and note required");}
        let recorder:String=self.db.query_row("SELECT recorder FROM attempts WHERE id=?1 AND state IN ('in_progress','outcome_unknown')",[id],|r|r.get(0))?;
        let _guard=RecorderGuard::acquire(&recorder)?;
        self.reconcile_locked(id,note)
    }
    fn reconcile_locked(&self,id:i64,note:&str)->Result<()>{
        if self.db.execute("INSERT INTO reconciliations SELECT id,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM attempts WHERE id=?1 AND state IN ('in_progress','outcome_unknown')",params![id,note])?!=1{bail!("Attempt is not unresolved");}
        Ok(())
    }
    // Read a consistent evidence snapshot; only the latest successful readback qualifies.
    pub(crate) fn verified_evidence(&self,id:i64)->Result<(crate::image::PreparedDisc,String,String,String)>{
        let (json,hash,recorder,at):(String,String,String,String)=self.db.query_row(
            "SELECT m.json,a.sha256,r.recorder,r.at FROM attempts a JOIN manifests m ON m.attempt_id=a.id JOIN readbacks r ON r.id=(SELECT max(id) FROM readbacks WHERE attempt_id=a.id) WHERE a.id=?1 AND a.state='written_unverified' AND r.passed=1",
            [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).context("No current successful readback evidence")?;
        let manifest=serde_json::from_str(&json)?;
        crate::image::validate_manifest(&manifest)?;
        Ok((manifest,hash,recorder,at))
    }
    pub fn list(&self)->Result<Vec<Job>>{
        let mut q=self.db.prepare("SELECT a.id,a.recorder,a.image,a.sha256,a.disc_number,a.label,a.state,a.detail,a.started,a.finished,r.note,r.at,(SELECT CASE passed WHEN 1 THEN 'content_verified' ELSE 'verification_failed' END FROM readbacks WHERE attempt_id=a.id ORDER BY id DESC LIMIT 1),q.passed,q.recorder,q.detail,q.at FROM attempts a LEFT JOIN reconciliations r ON r.attempt_id=a.id LEFT JOIN structure_checks q ON q.id=(SELECT max(id) FROM structure_checks WHERE attempt_id=a.id) ORDER BY a.id")?;
        let rows=q.query_map([],|r|Ok(Job{id:r.get(0)?,recorder:r.get(1)?,image:r.get(2)?,sha256:r.get(3)?,disc_number:r.get(4)?,label:r.get(5)?,state:r.get(6)?,detail:r.get(7)?,started:r.get(8)?,finished:r.get(9)?,reconciliation:r.get(10)?,reconciled_at:r.get(11)?,verification_status:r.get(12)?,quick_check:match r.get::<_,Option<bool>>(13)?{Some(passed)=>Some(QuickCheck{passed,recorder:r.get(14)?,detail:r.get(15)?,at:r.get(16)?}),None=>None}}))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn quick_checks_survive_reopen_without_reclassifying_full_readback(){
        let t=tempfile::tempdir().unwrap();let p=t.path().join("jobs.sqlite.daj");
        let j=Journal::create(&p).unwrap();
        let h="a".repeat(64);
        let m=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,estimated_used:2048,reserve:0,
            files:vec![crate::image::PreparedFile{source:"fixture".into(),archive:"file.bin".into(),bytes:1,sha256:h.clone()}]};
        let id=j.begin_bound("fixture",Path::new("missing.iso"),&h,&m).unwrap();
        assert!(j.record_structure_check(id,"fixture",true,"too early").is_err());
        j.finish(id,true,"fixture").unwrap();
        j.record_readback(id,"fixture",false,"full failure").unwrap();
        // Simulate an older v3 journal with no quick-check table.
        j.db.execute_batch("DROP TABLE structure_checks;").unwrap();drop(j);
        let j=Journal::open(&p).unwrap();
        assert!(j.list().unwrap()[0].quick_check.is_none());
        j.record_structure_check(id,"fixture",true,"names and sizes").unwrap();
        let row=j.list().unwrap().remove(0);
        assert!(row.quick_check.unwrap().passed);
        assert_eq!(row.verification_status.as_deref(),Some("verification_failed"));
        assert!(j.verified_evidence(id).is_err());
        j.record_structure_check(id,"fixture",false,"missing file").unwrap();drop(j);
        let j=Journal::open(&p).unwrap();let row=j.list().unwrap().remove(0);
        assert!(!row.quick_check.unwrap().passed);
        assert_eq!(row.verification_status.as_deref(),Some("verification_failed"));
        assert_eq!(j.db.query_row("SELECT count(*) FROM structure_checks",[],|r|r.get::<_,i64>(0)).unwrap(),2);
        assert!(j.check_overlap(&m).is_err());
    }
    #[test]fn independent_recorder_locks(){
        let t=tempfile::tempdir().unwrap();let a=RecorderGuard::acquire_in(t.path(),"A").unwrap();
        assert!(RecorderGuard::acquire_in(t.path(),"a").is_err());
        let _b=RecorderGuard::acquire_in(t.path(),"B").unwrap();drop(a);
        assert!(RecorderGuard::acquire_in(t.path(),"A").is_ok());
    }
    #[test]fn journal_reopens_and_blocks_uncertain_attempts(){
        let t=tempfile::tempdir().unwrap();let p=t.path().join("jobs.sqlite");let h="a".repeat(64);
        let j=Journal::create(&p).unwrap();
        let a=j.begin("A",Path::new("image.iso"),&h,1,"DISC_001").unwrap();drop(j);
        let j=Journal::open(&p).unwrap();assert_eq!(j.list().unwrap()[0].state,"in_progress");
        assert!(j.begin("a",Path::new("image.iso"),&h,1,"DISC_001").is_err());
        assert!(j.begin("A",Path::new("image.iso"),&h,1,"DISC_001").is_err());
        let b=j.begin("B",Path::new("image.iso"),&h,1,"DISC_001").unwrap();
        j.finish(a,false,"interrupted").unwrap();j.finish(b,true,"writer returned").unwrap();
        assert!(j.finish(b,true,"again").is_err());
        assert!(j.begin("A",Path::new("image.iso"),&h,1,"DISC_001").is_err());
        assert!(j.begin("B",Path::new("image.iso"),&h,1,"DISC_001").is_ok());
        assert!(Journal::create(&p).is_err());
        j.reconcile_locked(a,"Removed suspect disc").unwrap();
        assert!(j.reconcile_locked(a,"again").is_err());
        assert!(j.begin("A",Path::new("image.iso"),&h,1,"DISC_001").is_ok());
        assert_eq!(j.list().unwrap()[0].reconciliation.as_deref(),Some("Removed suspect disc"));
    }
}

#[cfg(test)]
#[test]fn bound_manifest_readback_history(){
    let t=tempfile::tempdir().unwrap();let p=t.path().join("jobs.sqlite");
    let j=Journal::create(&p).unwrap();let h="a".repeat(64);
    let a=j.begin("A",Path::new("image.iso"),&h,1,"DISC_001").unwrap();
    let m=crate::image::PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,reserve:0,estimated_used:2048,files:vec![crate::image::PreparedFile{source:"offline".into(),archive:"file.bin".into(),bytes:1,sha256:h}]};
    assert!(j.verification_manifest(a).is_err());
    j.bind_manifest(a,&m).unwrap();
    assert!(j.record_readback(a,"B",true,"premature").is_err());
    j.finish(a,true,"written").unwrap();drop(j);
    let j=Journal::open(&p).unwrap();
    assert_eq!(j.verification_manifest(a).unwrap().files[0].archive,"file.bin");
    j.record_readback(a,"B",false,"mismatch").unwrap();
    assert_eq!(j.list().unwrap()[0].verification_status.as_deref(),Some("verification_failed"));
    j.record_readback(a,"B",true,"matched").unwrap();
    assert_eq!(j.list().unwrap()[0].verification_status.as_deref(),Some("content_verified"));
    assert!(j.record_readback(999,"B",true,"missing").is_err());
}

#[cfg(test)]
#[test]fn legacy_journal_migration_preserves_unresolved_attempt(){
    let t=tempfile::tempdir().unwrap();let p=t.path().join("legacy.sqlite");
    let db=Connection::open(&p).unwrap();
    db.execute_batch("PRAGMA application_id=1145131850; PRAGMA user_version=1;
        CREATE TABLE attempts(id INTEGER PRIMARY KEY, recorder TEXT NOT NULL,image TEXT NOT NULL,sha256 TEXT NOT NULL,disc_number INTEGER NOT NULL,label TEXT NOT NULL,state TEXT NOT NULL,detail TEXT NOT NULL,started TEXT NOT NULL,finished TEXT);
        CREATE UNIQUE INDEX one_active_recorder ON attempts(recorder) WHERE state='in_progress';").unwrap();
    let h="a".repeat(64);
    db.execute("INSERT INTO attempts VALUES (1,'Drive-A','image.iso',?1,1,'DISC_001','in_progress','interrupted','2026-01-01',NULL)",[&h]).unwrap();
    drop(db);
    let j=Journal::open(&p).unwrap();
    assert_eq!(j.list().unwrap()[0].state,"in_progress");
    assert!(j.begin("drive-a",Path::new("image.iso"),&h,1,"DISC_001").is_err());
    assert!(j.verification_manifest(1).is_err());
    j.reconcile_locked(1,"Inspected and removed media").unwrap();
    drop(j);
    let j=Journal::open(&p).unwrap();
    assert_eq!(j.list().unwrap()[0].reconciliation.as_deref(),Some("Inspected and removed media"));
    assert!(j.begin("DRIVE-A",Path::new("image.iso"),&h,1,"DISC_001").is_ok());
}

#[cfg(test)]
#[test]fn project_link_and_repeat_guard(){
    use crate::image::{PreparedDisc,PreparedFile};
    let t=tempfile::tempdir().unwrap();let path=t.path().join("archive.sqlite.daj");
    let j=Journal::create(&path).unwrap();let h="a".repeat(64);
    let m=PreparedDisc{number:1,label:"DISC_001".into(),capacity:10000,reserve:0,estimated_used:2048,files:vec![PreparedFile{source:"source.bin".into(),archive:"Media/file.bin".into(),bytes:1,sha256:h.clone()}]};
    let link=j.snapshot(&path).unwrap().link;
    let id=j.begin_bound("A",Path::new("image.iso"),&h,&m).unwrap();
    let mut next=m.clone();next.number=2;next.label="DISC_002".into();
    assert!(j.begin_bound("B",Path::new("other.iso"),&h,&next).is_err());
    j.finish(id,true,"written").unwrap();drop(j);
    let j=link.open().unwrap();assert!(j.check_overlap(&next).is_err());
    j.record_readback(id,"A",false,"mismatch").unwrap();
    assert!(j.check_overlap(&next).is_err());
    j.record_readback(id,"A",true,"matched").unwrap();
    let snap=link.snapshot().unwrap();
    assert_eq!(snap.records[0].job.verification_status.as_deref(),Some("content_verified"));
    assert_eq!(snap.records[0].manifest.as_ref().unwrap().files[0].archive,"Media/file.bin");
    next.files[0].archive="Media/other.bin".into();next.files[0].source="other.bin".into();
    assert!(j.check_overlap(&next).is_ok());
    let wrong=t.path().join("wrong.sqlite");Journal::create(&wrong).unwrap();
    let wrong=Link{path:wrong.canonicalize().unwrap(),identity:link.identity.clone()};
    assert!(wrong.open().is_err());
}

#[cfg(test)]
#[test]fn pending_disc_status_uses_manifest_not_just_number(){
    let t=tempfile::tempdir().unwrap();let path=t.path().join("history.daj");
    let f=t.path().join("source.bin");std::fs::write(&f,b"test").unwrap();
    let p=crate::plan(&[crate::Entry{source:f,archive:"source.bin".into(),bytes:4,sha256:None}],100_000_000,0,crate::Strategy::Sequential).unwrap();
    let m=crate::image::prepare(&p,1).unwrap();let d=&p.discs[0];
    let j=Journal::create(&path).unwrap();let h="a".repeat(64);
    assert_eq!(planned_status(d,p.reserve,&[],false),PlannedStatus::Pending);
    assert_eq!(planned_status(d,p.reserve,&[],true),PlannedStatus::Unavailable);
    let id=j.begin_bound("A",Path::new("image.iso"),&h,&m).unwrap();
    assert_eq!(planned_status(d,p.reserve,&j.snapshot(&path).unwrap().records,false),PlannedStatus::Blocked);
    j.finish(id,true,"written").unwrap();
    assert_eq!(planned_status(d,p.reserve,&j.snapshot(&path).unwrap().records,false),PlannedStatus::Written);
    j.record_readback(id,"A",true,"matched").unwrap();
    assert_eq!(planned_status(d,p.reserve,&j.snapshot(&path).unwrap().records,false),PlannedStatus::Verified);
    let mut changed=d.clone();changed.files[0].bytes+=1;
    assert_eq!(planned_status(&changed,p.reserve,&j.snapshot(&path).unwrap().records,false),PlannedStatus::Blocked);
    j.record_readback(id,"A",false,"mismatch").unwrap();
    assert_eq!(planned_status(d,p.reserve,&j.snapshot(&path).unwrap().records,false),PlannedStatus::ReadbackFailed);
}
