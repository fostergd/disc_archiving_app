//! Explicit single-candidate media append review; no mutation before approved apply.
use super::*;
use crate::{media::ConnectionSettings,media_inventory as inv,media_match,refresh};
#[derive(Clone)]
pub struct Proposal{
    pub revision:String,pub settings:ConnectionSettings,pub observation_id:i64,pub file_id:u64,
    pub evidence:inv::SavedEvidence,pub addition:refresh::Addition,pub new_discs:Vec<Disc>,pub unassigned:Vec<Entry>,
}
fn eligible(r:&media_match::MatchReport)->bool{
    r.confirmed_readbacks==0&&r.owner_declarations==0&&r.imported_declarations==0&&!r.folder_overlap&&!r.other_mapping_overlap&&!r.planned_overlap&&!r.same_snapshot_alias&&r.unresolved_roots==0
}
pub fn propose(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,file_id:u64)->Result<Proposal>{
    let evidence=inv::saved_evidence(project,rev,c,id,file_id)?;
    let fresh=media_match::inspect(project,rev,c,id,file_id,evidence.shared.as_deref())?;
    if fresh!=evidence.report{bail!("Checksum or archive evidence changed; repeat review");}
    if !eligible(&fresh){bail!("Matching archive evidence or source overlap requires separate reconciliation");}
    let (p,actual)=crate::project::load_revision(project)?;
    if actual!=rev{bail!("Project changed; reopen and review");}
    let inventory=p.inventory.as_ref().context("Create initial inventory and plan first")?;
    if !inventory.errors.is_empty(){bail!("Resolve inventory errors before adding media");}
    let view=inv::load(project,rev,c)?;
    if view.stale||view.snapshot_id!=Some(id){bail!("Refresh media inventory first");}
    let snapshot=view.snapshot.context("No saved observation")?;
    let file=snapshot.review.files.iter().find(|f|f.file_id==file_id).context("Selected file absent")?;
    if snapshot.previous_id.is_some()&&!view.unresolved.iter().any(|e|e.change.kind==inv::Kind::AddedCandidate&&e.change.after_id==Some(file_id)&&e.change.after_path.as_deref()==Some(file.remote_path.as_str())){
        bail!("Only initial baseline files or unresolved new-file candidates may be appended");
    }
    if view.historical.iter().any(|e|e.change.kind!=inv::Kind::AddedCandidate&&(e.change.before_id==Some(file_id)||e.change.after_id==Some(file_id))){
        bail!("Selected identity has unresolved version or availability changes");
    }
    let (source,modified)=media_match::checked_file(file)?;
    let sha=evidence.report.sha256.clone();
    let name=source.file_name().and_then(|s|s.to_str()).context("Invalid media file name")?;
    let archive=format!("Media/{}/{}/{}/{}",c.instance,file.parent_id,file.file_id,name);
    let mut glob=GlobSetBuilder::new();
    for pat in &p.exclusions{glob.add(globset::GlobBuilder::new(&pat.replace('\\',"/")).case_insensitive(true).literal_separator(true).build()?);}
    let glob=glob.build()?;
    if archive.split('/').scan(String::new(),|prefix,part|{if !prefix.is_empty(){prefix.push('/');}prefix.push_str(part);Some(prefix.clone())}).any(|part|glob.is_match(part)){
        bail!("Selected file matches project exclusion");
    }
    if !p.extensions.is_empty()&&!source.extension().and_then(|s|s.to_str()).is_some_and(|ext|p.extensions.iter().any(|e|e.trim_start_matches('.').eq_ignore_ascii_case(ext))){bail!("Selected file does not match project extensions");}
    let entry=Entry{source,archive,bytes:file.bytes,sha256:Some(sha.clone())};
    let history=refresh::bound_history(&p)?;
    if refresh::known_hashes(&p,&history).get(&entry.bytes).is_some_and(|h|h.contains(&sha)){bail!("Matching known content; review before adding");}
    let overlaps=|e:&Entry|e.archive.eq_ignore_ascii_case(&entry.archive)||media_match::path_key(&e.source)==media_match::path_key(&entry.source)||e.source.canonicalize().is_ok_and(|v|media_match::path_key(&v)==media_match::path_key(&entry.source));
    if inventory.files.iter().any(&overlaps)||p.manual_archive.iter().any(|m|overlaps(&m.entry)){bail!("Existing inventory or declaration overlaps candidate");}
    for record in &history.records{if let Some(m)=&record.manifest{for f in &m.files{
        if overlaps(&Entry{source:f.source.clone(),archive:f.archive.clone(),bytes:f.bytes,sha256:Some(f.sha256.clone())}){bail!("Historical manifest overlaps candidate");}
    }}}
    let addition=refresh::Addition{entry,modified};
    let (new_discs,unassigned)=refresh::append_plan(project,&p,&history,std::slice::from_ref(&addition))?;
    if crate::project::load_revision(project)?.1!=rev{bail!("Project changed during proposal");}
    Ok(Proposal{revision:rev.into(),settings:c.clone(),observation_id:id,file_id,evidence,addition,new_discs,unassigned})
}
pub fn apply(project:&Path,proposal:&Proposal)->Result<String>{
    let current=propose(project,&proposal.revision,&proposal.settings,proposal.observation_id,proposal.file_id)?;
    if current.evidence!=proposal.evidence||current.addition!=proposal.addition||
        serde_json::to_value((&current.new_discs,&current.unassigned))?!=serde_json::to_value((&proposal.new_discs,&proposal.unassigned))?{bail!("Reviewed proposal changed; repeat review");}
    let (mut p,rev)=crate::project::load_revision(project)?;
    if rev!=proposal.revision{bail!("Project changed");}
    let history=refresh::bound_history(&p)?;
    let (discs,unassigned)=refresh::append_plan(project,&p,&history,std::slice::from_ref(&current.addition))?;
    if serde_json::to_value((&discs,&unassigned))?!=serde_json::to_value((&proposal.new_discs,&proposal.unassigned))?{bail!("Plan delta changed");}
    if refresh::file_stamp(&current.addition.entry)?!=current.addition.modified{bail!("Candidate changed");}
    if refresh::known_hashes(&p,&history).get(&current.addition.entry.bytes).is_some_and(|h|h.contains(&current.evidence.report.sha256)){bail!("New matching known content; repeat review");}
    let inventory=p.inventory.as_mut().context("Missing inventory")?;
    p.media_appended.push(current.addition.entry.clone());
    inventory.files.push(current.addition.entry);sort_entries(&mut inventory.files);
    let plan=p.plan.as_mut().context("Missing plan")?;
    plan.discs.extend(discs);plan.oversized.extend(unassigned);
    p.validate()?;crate::project::save_revision(project,&rev,&p)
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::{media::{Service,Mapping},media_api::{MediaFile,FileState,Review,Version}};
    #[test]fn approved_append_preserves_locked_plan_and_rejects_stale_proposal(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let old=root.join("old");let new=root.join("new");std::fs::create_dir(&old).unwrap();std::fs::create_dir(&new).unwrap();
        std::fs::write(old.join("old.bin"),b"old").unwrap();let path=new.join("new.bin");std::fs::write(&path,b"new").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),mappings:vec![Mapping{remote_root:"/tv".into(),local_root:new}]};
        let project=root.join("p.json.das");crate::project::create_managed(&project,&crate::project::Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&project).unwrap();p.sources=vec![old];p.media_connections=vec![c.clone()];
        p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());let mut plan=plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap();
        plan.discs[0].locked=true;let original=serde_json::to_value(&plan.discs[0]).unwrap();p.plan=Some(plan);
        let rev=crate::project::save_revision(&project,&rev,&p).unwrap();
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:"/tv/new.bin".into(),bytes:3,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(&path).unwrap().modified().unwrap())}]}).unwrap();
        let id=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();
        assert!(propose(&project,&rev,&c,id,1).is_err());
        let before=std::fs::read(&project).unwrap();inv::review_and_store(&project,&rev,&c,id,1,None).unwrap();
        let proposal=propose(&project,&rev,&c,id,1).unwrap();assert_eq!(std::fs::read(&project).unwrap(),before);
        assert_eq!(proposal.new_discs.len(),1);apply(&project,&proposal).unwrap();
        let (mut p,latest)=crate::project::load_revision(&project).unwrap();assert_eq!(p.media_appended.len(),1);
        let plan=p.plan.clone().unwrap();
        p.media_appended.clear();
        assert!(crate::project::save_revision(&project,&latest,&p).is_err());
        assert_eq!(serde_json::to_value(&plan.discs[0]).unwrap(),original);assert_eq!(plan.discs.len(),2);assert_eq!(plan.discs[1].files.len(),1);
        assert!(apply(&project,&proposal).is_err());
    }
}
