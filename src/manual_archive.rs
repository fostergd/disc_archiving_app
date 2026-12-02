//! Explicit external archive declarations; no invented recorder or verification evidence.
use super::*;
use crate::project::Project;

#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Mark{
    pub entry:Entry,
    pub modified:std::time::SystemTime,
    pub declared_at:std::time::SystemTime,
    pub note:String,
}
fn source_key(p:&Path)->String{
    let s=p.to_string_lossy();
    #[cfg(windows)]{s.to_lowercase()}
    #[cfg(not(windows))]{s.into_owned()}
}
fn same_path(a:&Entry,b:&Entry)->bool{
    source_key(&a.source)==source_key(&b.source)&&a.archive.eq_ignore_ascii_case(&b.archive)
}
fn compatible(a:&Entry,b:&Entry)->bool{
    same_path(a,b)&&a.bytes==b.bytes&&match (&a.sha256,&b.sha256){
        (Some(x),Some(y))=>x.eq_ignore_ascii_case(y),_=>true,
    }
}
pub fn validate(marks:&[Mark])->Result<()>{
    let mut seen=HashSet::new();
    for m in marks{
        if !m.entry.source.is_absolute()||m.entry.archive.is_empty()||
            !m.entry.sha256.as_ref().is_some_and(|h|h.len()==64&&h.bytes().all(|b|b.is_ascii_hexdigit()))||
            !seen.insert((source_key(&m.entry.source),m.entry.archive.to_lowercase())){
            bail!("Invalid or repeated external archive declaration");
        }
    }
    Ok(())
}
/// Saved inventory conservation check, not current filesystem assurance.
pub fn declared(marks:&[Mark],entry:&Entry)->bool{
    marks.iter().any(|m|compatible(&m.entry,entry))
}
fn stamp(e:&Entry)->Result<std::time::SystemTime>{
    let m=std::fs::symlink_metadata(&e.source)?;
    if redirected(&m)||!m.is_file()||m.len()!=e.bytes||e.source.canonicalize()?!=e.source{
        bail!("Source identity changed: {}",e.archive);
    }
    Ok(m.modified()?)
}
/// Metadata agreement is a version hint, not current cryptographic proof.
pub fn current_match(marks:&[Mark],entry:&Entry)->Result<Option<bool>>{
    let Some(m)=marks.iter().find(|m|same_path(&m.entry,entry))else{return Ok(None);};
    if !compatible(&m.entry,entry){return Ok(Some(false));}
    Ok(Some(stamp(entry)?==m.modified))
}
pub fn planning_files(marks:&[Mark],files:&[Entry])->Result<Vec<Entry>>{
    let mut result=Vec::new();
    for e in files{
        if current_match(marks,e)?!=Some(true){result.push(e.clone());}
    }
    Ok(result)
}
/// Mark only inventory entries before planning, or fresh new candidates in a
/// saved planned project. Existing assignments are never edited or relabeled.
pub fn mark_saved(path:&Path,revision:&str,selected:&[Entry],note:&str)->Result<String>{
    let (mut p,rev)=crate::project::load_revision(path)?;
    if rev!=revision{bail!("Project changed; reopen and review");}
    if selected.is_empty(){bail!("Select files to mark");}
    let allowed:Vec<Entry>=if p.plan.is_none(){
        let inventory=p.inventory.as_ref().context("Scan inventory first")?;
        if !inventory.errors.is_empty(){bail!("Resolve initial scan errors");}
        inventory.files.clone()
    }else{
        let report=crate::refresh::inspect_saved(path,revision)?;
        if !report.warnings.is_empty(){bail!("Resolve refresh warnings before declaring candidates");}
        report.rows.into_iter().filter(|r|r.kind==crate::refresh::Kind::New).map(|r|r.entry).collect()
    };
    let index:HashMap<_,_>=allowed.into_iter().map(|e|(e.archive.to_lowercase(),e)).collect();
    let mut keys=HashSet::new();
    for e in selected{
        if index.get(&e.archive.to_lowercase())!=Some(e)||!keys.insert(e.archive.to_lowercase())||
            p.manual_archive.iter().any(|m|same_path(&m.entry,e)){
            bail!("File selection is stale, repeated or already declared: {}",e.archive);
        }
    }
    for e in selected{
        let modified=stamp(e)?;
        let hash=digest_stage(&e.source,"Fingerprinting externally archived file",e.bytes)?;
        if stamp(e)?!=modified||e.sha256.as_ref().is_some_and(|old|!old.eq_ignore_ascii_case(&hash)){
            bail!("Source changed during declaration review: {}",e.archive);
        }
        let mut entry=e.clone();entry.sha256=Some(hash);
        p.manual_archive.push(Mark{entry,modified,declared_at:std::time::SystemTime::now(),note:note.trim().to_owned()});
    }
    crate::project::save_revision(path,revision,&p)
}
/// Undo only an owner declaration; never remove journal or disc evidence.
pub fn revoke_saved(path:&Path,revision:&str,source:&Path,archive:&str)->Result<String>{
    let (mut p,rev)=crate::project::load_revision(path)?;
    if rev!=revision{bail!("Project changed; reopen and review");}
    let i=p.manual_archive.iter().position(|m|m.entry.source==source&&m.entry.archive==archive).context("Declaration not found")?;
    p.manual_archive.remove(i);
    // Validation refuses to omit inventory entries without their declaration.
    // A separate reviewed plan reconciliation is needed in that case.
    p.validate().context("Cannot undo a declaration used to omit files from an existing plan; reconcile the plan first")?;
    crate::project::save_revision(path,revision,&p)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn declarations_persist_and_exclude_matching_version_without_fabricating_recording(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("media");std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old.bin"),b"old").unwrap();std::fs::write(root.join("new.bin"),b"new").unwrap();
        let path=t.path().join("archive.json.das");crate::project::create_managed(&path,&Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&path).unwrap();
        p.sources=vec![root.clone()];p.refreshable_sources=p.sources.clone();p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        let old=p.inventory.as_ref().unwrap().files.iter().find(|f|f.archive.ends_with("old.bin")).unwrap().clone();
        let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
        let rev=mark_saved(&path,&rev,&[old.clone()],"Previous disc").unwrap();
        let mut p=crate::project::load(&path).unwrap();assert_eq!(p.manual_archive.len(),1);
        assert!(p.recording_history.as_ref().unwrap().snapshot().unwrap().records.is_empty());
        let files=planning_files(&p.manual_archive,&p.inventory.as_ref().unwrap().files).unwrap();assert_eq!(files.len(),1);
        p.plan=Some(plan_mixed(&files,&p.capacities,p.reserve,p.strategy).unwrap());
        let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
        assert!(revoke_saved(&path,&rev,&old.source,&old.archive).is_err());
        let report=crate::refresh::inspect_saved(&path,&rev).unwrap();assert_eq!(report.count(crate::refresh::Kind::Declared),1);
        std::fs::write(root.join("old.bin"),b"changed").unwrap();
        let report=crate::refresh::inspect_saved(&path,&rev).unwrap();assert_eq!(report.count(crate::refresh::Kind::Changed),1);
        let mut legacy=serde_json::to_value(Project::default()).unwrap();legacy.as_object_mut().unwrap().remove("manual_archive");
        assert!(serde_json::from_value::<Project>(legacy).unwrap().manual_archive.is_empty());
    }
    #[test]
    fn mark_new_candidate_and_revoke_without_editing_existing_plan(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("media");std::fs::create_dir(&root).unwrap();std::fs::write(root.join("old.bin"),b"old").unwrap();
        let path=t.path().join("p.json.das");crate::project::create_managed(&path,&Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&path).unwrap();p.sources=vec![root.clone()];p.refreshable_sources=p.sources.clone();
        p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        let plan=serde_json::to_value(&p.plan).unwrap();let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
        std::fs::write(root.join("added.bin"),b"external").unwrap();
        let report=crate::refresh::inspect_saved(&path,&rev).unwrap();let e=report.rows.iter().find(|r|r.kind==crate::refresh::Kind::New).unwrap().entry.clone();
        let rev=mark_saved(&path,&rev,&[e.clone()],"").unwrap();
        assert_eq!(serde_json::to_value(crate::project::load(&path).unwrap().plan).unwrap(),plan);
        assert_eq!(crate::refresh::inspect_saved(&path,&rev).unwrap().count(crate::refresh::Kind::Declared),1);
        let rev=revoke_saved(&path,&rev,&e.source,&e.archive).unwrap();
        assert_eq!(crate::refresh::inspect_saved(&path,&rev).unwrap().count(crate::refresh::Kind::New),1);
    }
}
