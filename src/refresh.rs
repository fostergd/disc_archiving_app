//! Read-only refresh review against authoritative saved inventory, plan and journal.
//! This module never changes source files, disc assignments or recording status.
use super::*;
use crate::project::Project;

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum Kind{New,Known,Recorded,Changed,Conflict,Missing}
impl Kind{
    pub fn label(self)->&'static str{match self{
        Self::New=>"Candidate new file",Self::Known=>"Known path and size",Self::Recorded=>"Recorded path and size",
        Self::Changed=>"Size changed",Self::Conflict=>"Path conflict / review",Self::Missing=>"Not found in completed refresh"
    }}
}
#[derive(Debug,Serialize,Deserialize)]
pub struct Row{pub kind:Kind,pub entry:Entry}
#[derive(Debug,Serialize,Deserialize)]
pub struct Report{pub rows:Vec<Row>,pub warnings:Vec<String>,pub history_complete:bool}
impl Report{pub fn count(&self,kind:Kind)->usize{self.rows.iter().filter(|r|r.kind==kind).count()}}
fn key(path:&Path)->String{
    let s=path.to_string_lossy();
    #[cfg(windows)]{s.to_lowercase()}
    #[cfg(not(windows))]{s.into_owned()}
}
fn overlaps(a:&Path,b:&Path)->bool{
    let a=PathBuf::from(key(a));let b=PathBuf::from(key(b));
    a.starts_with(&b)||b.starts_with(&a)
}
#[derive(Default)]
struct Index{by_source:HashMap<String,Vec<(Entry,bool)>>,by_archive:HashMap<String,HashSet<String>>}
impl Index{
    fn add(&mut self,e:Entry,recorded:bool){
        let source=key(&e.source);
        self.by_archive.entry(e.archive.to_lowercase()).or_default().insert(source.clone());
        self.by_source.entry(source).or_default().push((e,recorded));
    }
    fn classify(&self,e:&Entry)->Kind{
        let source=key(&e.source);
        let archive=e.archive.to_lowercase();
        if self.by_archive.get(&archive).is_some_and(|paths|paths.iter().any(|p|p!=&source)){return Kind::Conflict;}
        match self.by_source.get(&source){
            None=>Kind::New,
            Some(old)=>{
                if old.iter().any(|(f,_)|f.archive.to_lowercase()!=archive){return Kind::Conflict;}
                if old.iter().any(|(f,_)|f.bytes!=e.bytes){return Kind::Changed;}
                if old.iter().any(|(_,recorded)|*recorded){Kind::Recorded}else{Kind::Known}
            }
        }
    }
}
pub fn inspect_saved(path:&Path,expected:&str)->Result<Report>{
    let (p,rev)=crate::project::load_revision(path)?;
    if rev!=expected{bail!("Saved project changed; reopen before refreshing");}
    let report=inspect(&p)?;
    if crate::project::load_revision(path)?.1!=expected{bail!("Saved project changed during refresh; repeat after reopening");}
    Ok(report)
}
pub fn inspect(p:&Project)->Result<Report>{
    p.validate()?;
    let inventory=p.inventory.as_ref().context("Scan the initial inventory before refreshing")?;
    if !inventory.errors.is_empty(){bail!("Resolve initial scan errors before refreshing");}
    let mut report=Report{rows:vec![],warnings:vec![],history_complete:false};
    let mut index=Index::default();
    for f in &inventory.files{index.add(f.clone(),false);}
    if let Some(plan)=&p.plan{for f in plan.discs.iter().flat_map(|d|&d.files).chain(&plan.oversized){index.add(f.clone(),false);}}
    match p.recording_history.as_ref().map(|l|l.snapshot()){
        Some(Ok(snapshot))=>{
            report.history_complete=true;
            for r in snapshot.records{
                if r.job.state!="written_unverified"&&r.job.reconciliation.is_some(){continue;}
                if let Some(m)=r.manifest{
                    for f in m.files{index.add(Entry{source:f.source,archive:f.archive,bytes:f.bytes,sha256:Some(f.sha256)},true);}
                }else{report.history_complete=false;report.warnings.push("A recording attempt lacks its manifest; review history before applying any additions".into());}
            }
        }
        Some(Err(e))=>report.warnings.push(format!("Original journal unavailable: {e:#}")),
        None=>report.warnings.push("No linked recording journal; historical recordings cannot be checked".into()),
    }
    // Resolve root identities only; static directory trees are never enumerated.
    // If any configured root cannot be resolved, overlap cannot be ruled out.
    let mut roots=Vec::new();
    let mut unresolved=false;
    for source in &p.sources{
        let resolved=(||->Result<PathBuf>{
            let m=std::fs::symlink_metadata(source)?;
            if redirected(&m){bail!("Redirected source");}
            Ok(source.canonicalize()?)
        })();
        match resolved{
            Ok(root)=>roots.push((source,root)),
            Err(e)=>{unresolved=true;report.warnings.push(format!("Source identity unavailable: {}: {e:#}",source.display()));}
        }
    }
    if unresolved{
        report.warnings.push("Refresh paused: overlapping sources cannot be ruled out while a configured root is unavailable. Saved inventory retained.".into());
        return Ok(report);
    }
    let options=ScanOptions{extensions:p.extensions.clone(),exclude:p.exclusions.clone(),hash:false};
    let mut candidates=Vec::new();
    let mut completed=Vec::new();
    for (i,(source,root)) in roots.iter().enumerate(){
        if !p.refreshable_sources.contains(source){continue;}
        if roots.iter().enumerate().any(|(j,(_,other))|j!=i&&overlaps(root,other)){
            report.warnings.push(format!("Overlapping source skipped: {}",source.display()));continue;
        }
        match scan(std::slice::from_ref(root),&options){
            Ok(current) if current.errors.is_empty()=>{
                // scan can exclude redirected roots rather than error; verify root
                // identity again before interpreting absence as a missing file.
                let same=std::fs::symlink_metadata(source).ok().is_some_and(|m|!redirected(&m))
                    &&source.canonicalize().ok().as_ref()==Some(root);
                if !same{report.warnings.push(format!("Source changed during refresh: {}",source.display()));continue;}
                completed.push(root.clone());candidates.extend(current.files);
            }
            Ok(current)=>report.warnings.push(format!("Incomplete refresh of {}: {} scan errors; inventory retained",source.display(),current.errors.len())),
            Err(e)=>report.warnings.push(format!("Refresh unavailable for {}: {e:#}",source.display())),
        }
    }
    let mut fresh=Index::default();
    let mut seen=HashSet::new();
    for f in &candidates{fresh.add(f.clone(),false);seen.insert(key(&f.source));}
    for f in candidates{
        let kind=if fresh.classify(&f)==Kind::Conflict{Kind::Conflict}else{index.classify(&f)};
        report.rows.push(Row{kind,entry:f});
    }
    for f in &inventory.files{
        if completed.iter().any(|r|PathBuf::from(key(&f.source)).starts_with(PathBuf::from(key(r))))&&!seen.contains(&key(&f.source)){
            report.rows.push(Row{kind:Kind::Missing,entry:f.clone()});
        }
    }
    report.rows.sort_by(|a,b|natural_cmp(&a.entry.archive,&b.entry.archive));
    Ok(report)
}

#[cfg(test)]
mod tests{
    use super::*;
    fn put(root:&Path,name:&str,data:&[u8]){std::fs::write(root.join(name),data).unwrap();}
    #[test]
    fn refresh_settings_persist_and_legacy_defaults_static(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
        let mut p=Project::default();p.sources.push(root.clone());p.refreshable_sources.push(root);
        let path=t.path().join("p.json.das");crate::project::save(&path,&p).unwrap();
        assert_eq!(crate::project::load(&path).unwrap().refreshable_sources,p.refreshable_sources);
        let mut old=serde_json::to_value(&p).unwrap();old.as_object_mut().unwrap().remove("refreshable_sources");
        assert!(serde_json::from_value::<Project>(old).unwrap().refreshable_sources.is_empty());
        p.refreshable_sources.push(t.path().join("foreign"));assert!(p.validate().is_err());
    }
    #[test]
    fn detects_new_changed_missing_without_walking_static_or_altering_saved_plan(){
        let t=tempfile::tempdir().unwrap();let active=t.path().join("active");let fixed=t.path().join("fixed");
        std::fs::create_dir(&active).unwrap();std::fs::create_dir(&fixed).unwrap();
        put(&active,"known.bin",b"1");put(&active,"changed.bin",b"2");put(&active,"missing.bin",b"3");put(&fixed,"old.bin",b"4");
        let mut p=Project::default();p.sources=vec![active.clone(),fixed.clone()];p.refreshable_sources=vec![active.clone()];
        p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        let path=t.path().join("p.json.das");let revision=crate::project::save_new_revision(&path,&p).unwrap();let before=std::fs::read(&path).unwrap();
        put(&active,"added.bin",b"new");put(&active,"changed.bin",b"changed");std::fs::remove_file(active.join("missing.bin")).unwrap();put(&fixed,"ignored.bin",b"new");
        let report=inspect_saved(&path,&revision).unwrap();
        for kind in [Kind::New,Kind::Known,Kind::Changed,Kind::Missing]{assert_eq!(report.count(kind),1);}
        assert!(!report.history_complete);assert!(report.rows.iter().all(|r|!r.entry.archive.contains("fixed")));
        assert_eq!(std::fs::read(&path).unwrap(),before);
        assert!(inspect_saved(&path,"stale").is_err());
        std::fs::remove_dir_all(&active).unwrap();let failed=inspect(&p).unwrap();
        assert!(failed.rows.is_empty()&&!failed.warnings.is_empty());
    }
    #[test]
    fn historical_and_path_collisions_are_not_new(){
        let mut idx=Index::default();
        let e=Entry{source:"file.bin".into(),archive:"folder/file.bin".into(),bytes:3,sha256:Some("a".repeat(64))};
        idx.add(e.clone(),true);assert_eq!(idx.classify(&e),Kind::Recorded);
        let mut changed=e.clone();changed.bytes+=1;assert_eq!(idx.classify(&changed),Kind::Changed);
        let mut alias=e;alias.source="other.bin".into();assert_eq!(idx.classify(&alias),Kind::Conflict);
    }
}
