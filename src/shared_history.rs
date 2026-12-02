//! Explicit reusable shared archive evidence catalog. Never treat cached or
//! unavailable source evidence as a fresh archive assertion.
use super::*;
use rusqlite::{Connection,OpenFlags,params};
use crate::manual_archive::EvidenceSnapshot;
const APP:i64=0x44415348;
fn regular(path:&Path)->Result<()>{
    let m=std::fs::symlink_metadata(path)?;
    if redirected(&m)||!m.is_file(){bail!("Shared catalog must be a regular file");}
    Ok(())
}
fn open(path:&Path,write:bool)->Result<Connection>{
    regular(path)?;
    let c=Connection::open_with_flags(path,if write{OpenFlags::SQLITE_OPEN_READ_WRITE}else{OpenFlags::SQLITE_OPEN_READ_ONLY})?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    let app:i64=c.pragma_query_value(None,"application_id",|r|r.get(0))?;
    let version:i64=c.pragma_query_value(None,"user_version",|r|r.get(0))?;
    if app!=APP||version!=1{bail!("Not a shared archive history catalog");}
    Ok(c)
}
pub fn create(path:&Path)->Result<()>{
    let parent=path.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let temp=tempfile::NamedTempFile::new_in(parent)?;
    {
        let c=Connection::open_with_flags(temp.path(),OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        c.execute_batch("PRAGMA synchronous=FULL; BEGIN IMMEDIATE; CREATE TABLE sources(path TEXT PRIMARY KEY, snapshot TEXT NOT NULL); PRAGMA application_id=1145131848; PRAGMA user_version=1; COMMIT;")?;
    }
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path).map_err(|e|e.error)?;
    Ok(())
}
pub fn register(catalog:&Path,project:&Path,expected:&str)->Result<usize>{
    let evidence=crate::manual_archive::collect_evidence(project)?;
    if evidence.revision!=expected{bail!("Project changed; reopen before registering history");}
    let mut c=open(catalog,true)?;
    let tx=c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let path=evidence.project.to_str().context("Non-Unicode project path")?;
    #[cfg(windows)]let path=path.to_lowercase();
    if crate::project::load_revision(project)?.1!=expected{bail!("Project changed during registration");}
    tx.execute("INSERT INTO sources(path,snapshot) VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET snapshot=excluded.snapshot",
        params![path,serde_json::to_string(&evidence)?])?;
    tx.commit()?;
    Ok(evidence.rows.len())
}
pub fn list(catalog:&Path)->Result<Vec<EvidenceSnapshot>>{
    let c=open(catalog,false)?;
    let mut q=c.prepare("SELECT snapshot FROM sources ORDER BY path")?;
    let rows=q.query_map([],|r|r.get::<_,String>(0))?;
    let mut result=Vec::new();
    for row in rows{result.push(serde_json::from_str(&row?)?);}
    Ok(result)
}
pub fn import(catalog:&Path,project:&Path,expected:&str)->Result<(String,usize)>{
    let (mut p,rev)=crate::project::load_revision(project)?;
    if rev!=expected||p.plan.is_some(){bail!("Use a saved inventory without a plan for shared history import");}
    let self_path=project.canonicalize()?;
    let mut evidence=vec![];
    for saved in list(catalog)?{
        if saved.project==self_path{continue;}
        let current=crate::manual_archive::collect_evidence(&saved.project)
            .context("Registered project unavailable; refresh or inspect the shared catalog")?;
        if current!=saved{bail!("Registered project or journal evidence changed; register its current revision before importing");}
        evidence.extend(current.rows);
    }
    crate::manual_archive::apply_evidence(project,expected,&mut p,&evidence)
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn shared_catalog_import_requires_current_evidence_and_never_overwrites(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("movie.bin"),b"movie").unwrap();
        let db=t.path().join("history.sqlite.dac");create(&db).unwrap();assert!(create(&db).is_err());
        let a=t.path().join("a.json.das");let b=t.path().join("b.json.das");
        for path in [&a,&b]{
            let mut p=crate::project::Project::default();p.sources=vec![root.clone()];p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
            crate::project::save(path,&p).unwrap();
        }
        let (p,rev)=crate::project::load_revision(&a).unwrap();let e=p.inventory.unwrap().files[0].clone();
        let rev=crate::manual_archive::mark_saved(&a,&rev,&[e.clone()],"external").unwrap();
        assert_eq!(register(&db,&a,&rev).unwrap(),1);assert_eq!(list(&db).unwrap().len(),1);
        let (_,br)=crate::project::load_revision(&b).unwrap();
        let (br,count)=import(&db,&b,&br).unwrap();assert_eq!(count,1);
        let br=crate::manual_archive::revoke_saved(&b,&br,&e.source,&e.archive).unwrap();
        let rev=crate::manual_archive::revoke_saved(&a,&rev,&e.source,&e.archive).unwrap();
        assert!(import(&db,&b,&br).is_err());assert_eq!(register(&db,&a,&rev).unwrap(),0);
        assert_eq!(import(&db,&b,&br).unwrap().1,0);
    }
}
