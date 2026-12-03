//! Explicit external archive declarations; no invented recorder or verification evidence.
use super::*;
use crate::project::Project;

#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Mark{
    pub entry:Entry,
    pub modified:std::time::SystemTime,
    pub declared_at:std::time::SystemTime,
    pub note:String,
    /// Imported evidence retains provenance; never claims a local recorder write.
    #[serde(default)]
    pub imported_from:Option<String>,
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
fn occupied(path:&Path)->Result<bool>{
    match std::fs::symlink_metadata(path){Ok(_)=>Ok(true),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),Err(e)=>Err(e.into())}
}
/// Return the current, safely removable pending assignments. Unknown image
/// metadata conservatively blocks editing rather than guessing.
pub(crate) fn editable_pending(path:&Path,p:&Project)->Result<Vec<Entry>>{
    let Some(plan)=&p.plan else{return Ok(vec![]);};
    let history=p.recording_history.as_ref().context("Link original recording journal first")?.snapshot()?;
    if history.records.iter().any(|r|r.job.state!="written_unverified"&&r.job.reconciliation.is_none()){
        bail!("Resolve uncertain recording attempts before changing pending assignments");
    }
    let mut prepared=Vec::new();
    for image in &p.prepared_images{
        let (receipt,_)=crate::image::load_managed_image(image)?.context("Prepared image metadata unavailable; inspect before changing assignments")?;
        prepared.push((receipt.number,receipt.label.to_lowercase()));
    }
    let dir=crate::image::project_image_directory(path,&p.storage)?;
    match std::fs::symlink_metadata(&dir){
        Ok(meta) if !meta.is_dir()||redirected(&meta)=>bail!("Project image directory is redirected or invalid"),
        Err(e) if e.kind()!=std::io::ErrorKind::NotFound=>return Err(e.into()),
        _=>{}
    }
    let mut files=Vec::new();
    for d in &plan.discs{
        if d.locked||!crate::jobs::planned_status(d,plan.reserve,&history.records,false).pending()
            ||prepared.iter().any(|(n,l)|*n==d.number||l==&d.label.to_lowercase()){continue;}
        let iso=dir.join(format!("{}.iso",d.label));
        if occupied(&iso)?||occupied(&crate::file_kind::Kind::Manifest.normalize(&iso)?)?{continue;}
        files.extend(d.files.iter().cloned());
    }
    // Oversized files have no physical assignment. Still honor history and
    // prepared image overlap (a legacy plan can contain old paths).
    for f in &plan.oversized{
        let has_overlap=history.records.iter().any(|r|{
            if r.job.state!="written_unverified"&&r.job.reconciliation.is_some(){return false;}
            r.manifest.as_ref().is_none_or(|m|m.files.iter().any(|old|
                source_key(&old.source)==source_key(&f.source)||old.archive.to_lowercase()==f.archive.to_lowercase()))
        });
        if !has_overlap&&prepared.is_empty(){files.push(f.clone());}
    }
    Ok(files)
}
fn detach_declared(path:&Path,p:&mut Project,selected:&[Entry])->Result<()>{
    let Some(plan)=&p.plan else{return Ok(());};
    let assigned:Vec<_>=plan.discs.iter().flat_map(|d|&d.files).chain(&plan.oversized)
        .filter(|f|selected.iter().any(|e|e==*f)).cloned().collect();
    if assigned.is_empty(){return Ok(());}
    let allowed=editable_pending(path,p)?;
    if assigned.iter().any(|f|!allowed.contains(f)){bail!("Selection includes locked, recorded, prepared or otherwise protected assignments");}
    let plan=p.plan.as_mut().unwrap();
    for d in &mut plan.discs{
        d.files.retain(|f|!assigned.contains(f));
        d.estimated_used=d.files.iter().map(cost).sum();
    }
    plan.oversized.retain(|f|!assigned.contains(f));
    // Keep empty disc identities and all other assignments intact.
    Ok(())
}
/// Mark inventory entries, fresh new candidates, or explicitly selected
/// safely removable pending assignments. No locked/prepared/written disc edit.
pub fn mark_saved(path:&Path,revision:&str,selected:&[Entry],note:&str)->Result<String>{
    let (mut p,rev)=crate::project::load_revision(path)?;
    if rev!=revision{bail!("Project changed; reopen and review");}
    if selected.is_empty(){bail!("Select files to mark");}
    let allowed:Vec<Entry>=if p.plan.is_none(){
        let inventory=p.inventory.as_ref().context("Scan inventory first")?;
        if !inventory.errors.is_empty(){bail!("Resolve initial scan errors");}
        inventory.files.clone()
    }else{
        let mut allowed=editable_pending(path,&p)?;
        // Static sources do not need a refresh to mark pending files.
        if selected.iter().any(|e|!allowed.contains(e)){
            let report=crate::refresh::inspect_saved(path,revision)?;
            if !report.warnings.is_empty(){bail!("Resolve refresh warnings before declaring candidates");}
            allowed.extend(report.rows.into_iter().filter(|r|r.kind==crate::refresh::Kind::New).map(|r|r.entry));
        }
        allowed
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
        p.manual_archive.push(Mark{entry,modified,declared_at:std::time::SystemTime::now(),note:note.trim().to_owned(),imported_from:None});
    }
    detach_declared(path,&mut p,selected)?;
    crate::project::save_revision(path,revision,&p)
}
/// Undo only an owner declaration; never remove journal or disc evidence.
pub fn revoke_saved(path:&Path,revision:&str,source:&Path,archive:&str)->Result<String>{
    let (mut p,rev)=crate::project::load_revision(path)?;
    if rev!=revision{bail!("Project changed; reopen and review");}
    let i=p.manual_archive.iter().position(|m|m.entry.source==source&&m.entry.archive==archive).context("Declaration not found")?;
    let mark=p.manual_archive.remove(i);
    // Restore an omitted inventory entry to unassigned, not a physical disc.
    // Its saved metadata is retained; normal preparation still checks content.
    if let (Some(plan),Some(inventory))=(&mut p.plan,&p.inventory){
        for f in &inventory.files{
            if compatible(&mark.entry,f)&&!declared(&p.manual_archive,f)
                &&!plan.discs.iter().flat_map(|d|&d.files).chain(&plan.oversized).any(|e|e==f){
                plan.oversized.push(f.clone());
            }
        }
        sort_entries(&mut plan.oversized);
    }
    p.validate()?;
    crate::project::save_revision(path,revision,&p)
}

/// Reuse a saved archive project as a durable cross-project history source.
/// Only owner declarations and successful full readbacks qualify. A new
/// local fingerprint must agree; merely sharing a name or size is insufficient.
/// No source project, source journal or existing target plan is modified.
pub fn import_saved(path:&Path,revision:&str,other:&Path)->Result<(String,usize)>{
    if path.canonicalize()?==other.canonicalize()?{bail!("Choose a different saved project");}
    let (mut target,rev)=crate::project::load_revision(path)?;
    if rev!=revision{bail!("Project changed; reopen and review");}
    if target.plan.is_some(){bail!("Import external history before creating a plan; existing assignments are not silently changed");}
    let evidence=collect_evidence(other)?;
    apply_evidence(path,revision,&mut target,&evidence.rows)
}
#[derive(Debug,Clone,Serialize,Deserialize,PartialEq,Eq)]
pub struct Evidence{
    pub entry:Entry,pub note:String,pub provenance:String,
}
#[derive(Debug,Clone,Serialize,Deserialize,PartialEq,Eq)]
pub struct EvidenceSnapshot{
    pub project:PathBuf,pub revision:String,pub rows:Vec<Evidence>,
}
pub fn collect_evidence(other:&Path)->Result<EvidenceSnapshot>{
    let (origin,origin_rev)=crate::project::load_revision(other)?;
    let provenance=format!("{} | saved project revision {}",origin.name,origin_rev);
    // Do not recursively re-export imported declarations as independent
    // claims: register the original source of those claims instead.
    let mut evidence:Vec<Evidence>=origin.manual_archive.iter().filter(|m|m.imported_from.is_none()).map(|m|
        Evidence{entry:m.entry.clone(),note:format!("Owner declaration: {}",m.note),provenance:provenance.clone()}).collect();
    if let Some(link)=&origin.recording_history{
        for r in link.snapshot()?.records{
            if r.job.state!="written_unverified"||r.job.verification_status.as_deref()!=Some("content_verified"){continue;}
            if let Some(manifest)=r.manifest{
                for f in manifest.files{
                    evidence.push(Evidence{entry:Entry{source:f.source,archive:f.archive,bytes:f.bytes,sha256:Some(f.sha256)},note:format!("Successful full readback in source journal, disc {}",r.job.label),provenance:provenance.clone()});
                }
            }
        }
    }
    if crate::project::load_revision(other)?.1!=origin_rev{bail!("Source project changed during evidence collection");}
    Ok(EvidenceSnapshot{project:other.canonicalize()?,revision:origin_rev,rows:evidence})
}
pub(crate) fn apply_evidence(path:&Path,revision:&str,target:&mut Project,evidence:&[Evidence])->Result<(String,usize)>{
    if target.plan.is_some(){bail!("Import external history before planning");}
    let mut by_path:HashMap<String,Vec<usize>>=HashMap::new();
    let mut by_hash:HashMap<(u64,String),Vec<usize>>=HashMap::new();
    for (i,row) in evidence.iter().enumerate(){
        let e=&row.entry;
        by_path.entry(source_key(&e.source)).or_default().push(i);
        if let Some(h)=&e.sha256{by_hash.entry((e.bytes,h.to_ascii_lowercase())).or_default().push(i);}
    }
    let inventory=target.inventory.as_ref().context("Scan target inventory first")?;
    if !inventory.errors.is_empty(){bail!("Resolve inventory errors before importing");}
    let mut marks=Vec::new();
    for e in &inventory.files{
        if target.manual_archive.iter().any(|m|same_path(&m.entry,e)){continue;}
        let mut choices=by_path.get(&source_key(&e.source)).cloned().unwrap_or_default();
        if let Some(h)=&e.sha256{if let Some(ids)=by_hash.get(&(e.bytes,h.to_ascii_lowercase())){choices.extend(ids);}}
        choices.retain(|&i|evidence[i].entry.bytes==e.bytes);
        if choices.is_empty(){continue;}
        let modified=stamp(e)?;
        let hash=digest_stage(&e.source,"Matching external archive evidence",e.bytes)?;
        if stamp(e)?!=modified||e.sha256.as_ref().is_some_and(|h|!h.eq_ignore_ascii_case(&hash)){bail!("Source changed during import: {}",e.archive);}
        if let Some(i)=choices.into_iter().find(|&i|evidence[i].entry.sha256.as_ref().is_some_and(|h|h.eq_ignore_ascii_case(&hash))){
            let mut entry=e.clone();entry.sha256=Some(hash);
            marks.push(Mark{entry,modified,declared_at:std::time::SystemTime::now(),note:evidence[i].note.clone(),
                imported_from:Some(evidence[i].provenance.clone())});
        }
    }
    let count=marks.len();
    if count==0{return Ok((revision.to_owned(),0));}
    target.manual_archive.extend(marks);
    let next=crate::project::save_revision(path,revision,target)?;
    Ok((next,count))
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
        // Revoke is covered separately; keep declaration for refresh checks.
        let report=crate::refresh::inspect_saved(&path,&rev).unwrap();assert_eq!(report.count(crate::refresh::Kind::Declared),1);
        std::fs::write(root.join("old.bin"),b"changed").unwrap();
        let report=crate::refresh::inspect_saved(&path,&rev).unwrap();assert_eq!(report.count(crate::refresh::Kind::Changed),1);
        let mut legacy=serde_json::to_value(Project::default()).unwrap();legacy.as_object_mut().unwrap().remove("manual_archive");
        assert!(serde_json::from_value::<Project>(legacy).unwrap().manual_archive.is_empty());
    }
    #[test]
    fn pending_reconciliation_preserves_locked_discs_and_reuses_external_history(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("media");std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.bin"),vec![1;4096]).unwrap();std::fs::write(root.join("b.bin"),vec![2;4096]).unwrap();
        let path=t.path().join("first.json.das");crate::project::create_managed(&path,&Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&path).unwrap();
        p.sources=vec![root.clone()];p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        p.capacities=vec![8192];p.reserve=0;p.strategy=Strategy::Sequential;
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        p.plan.as_mut().unwrap().discs[0].locked=true;
        let a=p.plan.as_ref().unwrap().discs[0].files[0].clone();
        let b=p.plan.as_ref().unwrap().discs[1].files[0].clone();
        let locked=serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap();
        let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
        assert!(mark_saved(&path,&rev,&[a],"external").is_err());
        let image_dir=crate::image::project_image_directory(&path,&p.storage).unwrap();
        std::fs::create_dir(&image_dir).unwrap();let iso=image_dir.join("DISC_002.iso");std::fs::write(&iso,b"placeholder").unwrap();
        assert!(mark_saved(&path,&rev,&[b.clone()],"external").is_err());
        std::fs::remove_file(&iso).unwrap();
        let origin_rev=mark_saved(&path,&rev,&[b.clone()],"external").unwrap();
        let p=crate::project::load(&path).unwrap();
        assert_eq!(serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap(),locked);
        assert!(p.plan.as_ref().unwrap().discs[1].files.is_empty());
        assert_eq!(p.manual_archive.len(),1);
        let other=t.path().join("second.json.das");crate::project::create_managed(&other,&Project::default()).unwrap();
        let (mut q,rev)=crate::project::load_revision(&other).unwrap();q.sources=vec![root];q.inventory=p.inventory;
        let rev=crate::project::save_revision(&other,&rev,&q).unwrap();
        let (_,count)=import_saved(&other,&rev,&path).unwrap();assert_eq!(count,1);
        let q=crate::project::load(&other).unwrap();assert!(q.manual_archive[0].imported_from.is_some());
        assert_eq!(planning_files(&q.manual_archive,&q.inventory.unwrap().files).unwrap().len(),1);
        // The target import must not authorize an edit to the origin.
        assert!(revoke_saved(&path,&rev,&b.source,&b.archive).is_err());
        let _=revoke_saved(&path,&origin_rev,&b.source,&b.archive).unwrap();
        let restored=crate::project::load(&path).unwrap();
        assert_eq!(restored.plan.as_ref().unwrap().oversized,vec![b]);
        assert_eq!(serde_json::to_value(&restored.plan.as_ref().unwrap().discs[0]).unwrap(),locked);
        assert!(restored.manual_archive.is_empty());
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
