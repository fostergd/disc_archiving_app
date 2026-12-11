//! Explicit reviewed media batch append; no mutation before approved apply.
use super::*;
use crate::{media::ConnectionSettings,media_inventory as inv,media_match,refresh};
/// Bounded explicit review transaction size, not a library-size limit.
pub const MAX_BATCH:usize=44_000;
pub const MAX_METADATA_ISSUES:usize=8192;
/// Conservative serialized-payload estimate for retained transaction data,
/// not an allocator or total process working-set guarantee.
const MAX_TRANSACTION_DRAFT_BYTES:usize=128*1024*1024;
fn charge_budget(used:&mut usize,amount:usize,limit:usize)->Result<()>{
    *used=used.saturating_add(amount);
    if *used>limit{bail!("Review retained-draft estimate exceeds safe memory budget; narrow selection. No plan was applied");}
    Ok(())
}
fn settings_estimate(c:&ConnectionSettings)->Result<usize>{Ok(serde_json::to_vec(c)?.len().saturating_mul(4).saturating_add(2048))}
fn selection_budget(rows:&[Selection])->Result<()>{selection_budget_with_limit(rows,MAX_TRANSACTION_DRAFT_BYTES)}
fn selection_budget_with_limit(rows:&[Selection],limit:usize)->Result<()>{
    let mut used=0usize;let mut last:Option<&ConnectionSettings>=None;let mut estimate=0usize;
    for row in rows{
        progress::checkpoint()?;
        if last!=Some(&row.settings){estimate=settings_estimate(&row.settings)?;last=Some(&row.settings);}
        charge_budget(&mut used,estimate,limit)?;
    }
    Ok(())
}
/// Merge explicitly selected file IDs into a queue, without quadratic
/// per-file removal or allocating a replacement before checking its bounds.
pub fn merge_selection_queue(queue:&[Selection],c:&ConnectionSettings,id:i64,files:&std::collections::BTreeSet<u64>)->Result<Vec<Selection>>{
    if files.is_empty()||id<=0||files.contains(&0){bail!("Choose files from a complete saved observation");}
    c.validate()?;
    let keep=|s:&&Selection|!s.settings.instance.eq_ignore_ascii_case(&c.instance)||!files.contains(&s.file_id);
    let mut used=0usize;let mut total=files.len();
    if total>MAX_BATCH{bail!("Selection exceeds {MAX_BATCH} media candidates");}
    charge_budget(&mut used,settings_estimate(c)?.saturating_mul(total),MAX_TRANSACTION_DRAFT_BYTES)?;
    let mut last:Option<&ConnectionSettings>=None;let mut estimate=0usize;
    for row in queue.iter().filter(keep){
        progress::checkpoint()?;
        if row.settings.instance.eq_ignore_ascii_case(&c.instance)&&(row.settings!=*c||row.observation_id!=id){
            bail!("Queued files belong to an earlier provider observation; clear the queue and select again");
        }
        total+=1;if total>MAX_BATCH{bail!("Selection exceeds {MAX_BATCH} media candidates");}
        if last!=Some(&row.settings){estimate=settings_estimate(&row.settings)?;last=Some(&row.settings);}
        charge_budget(&mut used,estimate,MAX_TRANSACTION_DRAFT_BYTES)?;
    }
    let mut next=Vec::with_capacity(total);
    next.extend(queue.iter().filter(keep).cloned());
    next.extend(files.iter().map(|&file_id|Selection{settings:c.clone(),observation_id:id,file_id}));
    Ok(next)
}
/// Metadata diagnostics may inspect a larger selection without authorizing a plan.
pub const MAX_PREFLIGHT:usize=100_000;
const MAX_PREFLIGHT_DRAFT_BYTES:usize=128*1024*1024;
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub struct Provenance{
    pub entry:Entry,pub settings:ConnectionSettings,pub observation_id:i64,pub parent_id:u64,pub file_id:u64,
    pub remote_path:String,pub modified:std::time::SystemTime,pub reviewed_utc_ms:u64,
    /// A recovered association attests current matching content, not the original historical observation.
    #[serde(default,skip_serializing_if="is_false")]
    pub recovered:bool,
    /// Prior accepted archive identity, not a claim that its source is still present.
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub supersedes:Option<String>,
}
fn is_false(v:&bool)->bool{!*v}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Selection{pub settings:ConnectionSettings,pub observation_id:i64,pub file_id:u64}
#[derive(Clone)]
pub struct Proposal{
    pub revision:String,pub settings:ConnectionSettings,pub observation_id:i64,pub file_ids:Vec<u64>,pub selections:Vec<Selection>,
    pub evidence:Vec<inv::SavedEvidence>,pub additions:Vec<refresh::Addition>,pub provenance:Vec<Provenance>,
    pub new_discs:Vec<Disc>,pub unassigned:Vec<Entry>,pub initial:bool,
}
fn planning_base(mut base:crate::project::Project,history:&crate::jobs::Snapshot)->Result<crate::project::Project>{
    if base.plan.is_none(){
        if !base.media_appended.is_empty()||!base.media_provenance.is_empty()||!base.media_relocations.is_empty()||!base.manual_archive.is_empty()||!base.prepared_images.is_empty()||!history.records.is_empty(){
            bail!("Initial mixed planning requires a managed project with no existing archive evidence");
        }
        if base.sources.is_empty(){
            if base.inventory.as_ref().is_some_and(|i|!i.files.is_empty()||!i.errors.is_empty()){bail!("Imported inventory requires an existing plan before media additions");}
            base.inventory=Some(Inventory::default());
        }else{
            // Match the explicitly saved folder inventory; do not silently
            // include newly discovered files. Hash all local files so the
            // proposed mixed plan and apply recheck are content-bound.
            let saved=base.inventory.as_ref().context("Scan and save selected local sources before mixed planning")?;
            if !saved.errors.is_empty(){bail!("Resolve local scan errors before mixed planning");}
            let fresh=refresh::scan_selected(&base.sources,&ScanOptions{extensions:base.extensions.clone(),exclude:base.exclusions.clone(),hash:true},&base.source_selection)?;
            if !fresh.errors.is_empty()||fresh.files.len()!=saved.files.len()||fresh.excluded!=saved.excluded{bail!("Local inventory changed; rescan and save before reviewing mixed plan");}
            // Compare the same natural archive ordering using references,
            // without cloning the two complete inventories or mutating hashes.
            let mut old:Vec<_>=saved.files.iter().map(|f|(f.archive.to_lowercase(),f)).collect();
            let mut now:Vec<_>=fresh.files.iter().map(|f|(f.archive.to_lowercase(),f)).collect();
            old.sort_by(|(ka,a),(kb,b)|natural_cmp_folded(&a.archive,&b.archive,ka,kb));
            now.sort_by(|(ka,a),(kb,b)|natural_cmp_folded(&a.archive,&b.archive,ka,kb));
            for ((_,expected),(_,actual)) in old.iter().zip(&now){
                progress::checkpoint()?;
                if expected.source!=actual.source||expected.archive!=actual.archive||expected.bytes!=actual.bytes||
                    (expected.sha256.is_some()&&expected.sha256!=actual.sha256){bail!("Local inventory changed; rescan and save before reviewing mixed plan");}
            }
            base.inventory=Some(fresh);
        }
        base.plan=Some(Plan{strategy:base.strategy,reserve:base.reserve,discs:vec![],oversized:vec![]});
    }
    Ok(base)
}
fn eligible(r:&media_match::MatchReport)->bool{
    r.confirmed_readbacks==0&&r.owner_declarations==0&&r.imported_declarations==0&&!r.folder_overlap&&!r.other_mapping_overlap&&!r.planned_overlap&&!r.same_snapshot_alias&&r.unresolved_roots==0
}
#[derive(PartialEq,Eq)]
struct ExistingPaths{archives:HashSet<String>,sources:HashSet<String>}
fn existing_paths(p:&crate::project::Project,history:&crate::jobs::Snapshot)->Result<ExistingPaths>{
    let mut index=ExistingPaths{archives:HashSet::new(),sources:HashSet::new()};
    let mut add=|archive:&str,source:&Path|->Result<()>{
        progress::checkpoint()?;
        index.archives.insert(archive.to_ascii_lowercase());
        index.sources.insert(media_match::path_key(source));
        if let Ok(path)=source.canonicalize(){index.sources.insert(media_match::path_key(&path));}
        Ok(())
    };
    for e in &p.inventory.as_ref().context("Missing inventory")?.files{add(&e.archive,&e.source)?;}
    for mark in &p.manual_archive{add(&mark.entry.archive,&mark.entry.source)?;}
    for record in &history.records{if let Some(manifest)=&record.manifest{for e in &manifest.files{add(&e.archive,&e.source)?;}}}
    Ok(index)
}
type UnknownEntries<'a>=HashMap<u64,Vec<&'a Entry>>;
type UnknownHashes=HashMap<u64,(Vec<(PathBuf,std::time::SystemTime,String)>,HashSet<String>)>;
fn unknown_entries(p:&crate::project::Project)->Result<UnknownEntries<'_>>{
    let mut index=UnknownEntries::new();
    for e in &p.inventory.as_ref().context("Missing inventory")?.files{
        progress::checkpoint()?;
        if e.sha256.is_none(){index.entry(e.bytes).or_default().push(e);}
    }
    Ok(index)
}
fn unknown_hashes(index:&UnknownEntries<'_>,size:u64,cache:&mut UnknownHashes)->Result<()>{
    if cache.contains_key(&size){return Ok(());}
    let mut rows=vec![];let mut hashes=HashSet::new();
    if let Some(entries)=index.get(&size){
        for e in entries{
            progress::checkpoint()?;
            let before=refresh::file_stamp(e)?;
            let hash=digest_stage(&e.source,"Checking same-size existing inventory content",e.bytes)?;
            if refresh::file_stamp(e)?!=before{bail!("Existing file changed during duplicate review");}
            hashes.insert(hash.to_ascii_lowercase());
            rows.push((e.source.clone(),before,hash));
        }
    }
    cache.insert(size,(rows,hashes));Ok(())
}
struct CandidateIndex<'a>{
    baseline:&'a HashSet<u64>,
    added:HashSet<(u64,&'a str)>,
    changed:HashSet<u64>,
}
impl<'a> CandidateIndex<'a>{
    fn new(view:&'a inv::View)->Self{
        Self{baseline:&view.baseline_ids,
            added:view.unresolved.iter().filter(|e|e.change.kind==inv::Kind::AddedCandidate).filter_map(|e|Some((e.change.after_id?,e.change.after_path.as_deref()?))).collect(),
            changed:view.historical.iter().filter(|e|e.change.kind!=inv::Kind::AddedCandidate).flat_map(|e|[e.change.before_id,e.change.after_id]).flatten().collect()}
    }
    fn eligible(&self,id:u64,path:&str)->bool{self.baseline.contains(&id)||self.added.contains(&(id,path))}
}
fn candidate(c:&ConnectionSettings,id:i64,file:&crate::media_api::MediaFile,view:&inv::View,index:&CandidateIndex<'_>,accepted:&HashSet<(String,u64)>,glob:&globset::GlobSet,evidence:inv::SavedEvidence,fresh:media_match::MatchReport,p:&crate::project::Project,paths:&ExistingPaths,known:&HashMap<u64,HashSet<String>>,unknown_index:&UnknownEntries<'_>,unknown:&mut UnknownHashes)->Result<(inv::SavedEvidence,refresh::Addition,Provenance)>{
    let file_id=file.file_id;
    if fresh!=evidence.report{bail!("Checksum or archive evidence changed; repeat review");}
    if !eligible(&fresh){bail!("Matching archive evidence or source overlap requires separate reconciliation");}
    let inventory=p.inventory.as_ref().context("Create initial inventory and plan first")?;
    if !inventory.errors.is_empty(){bail!("Resolve inventory errors before adding media");}
    if view.stale||view.snapshot_id!=Some(id){bail!("Refresh media inventory first");}
    if !index.eligible(file_id,&file.remote_path){
        bail!("Only initial baseline files or unresolved new-file candidates may be appended");
    }
    if index.changed.contains(&file_id){
        bail!("Selected identity has unresolved version or availability changes");
    }
    if accepted.contains(&(c.instance.to_ascii_lowercase(),file_id)){
        bail!("Media identity already accepted; inspect version provenance instead of appending it again");
    }
    let (source,modified)=media_match::checked_file(file)?;
    let sha=evidence.report.sha256.clone();
    let name=source.file_name().and_then(|s|s.to_str()).context("Invalid media file name")?;
    let archive=format!("Media/{}/{}/{}/{}",c.instance,file.parent_id,file.file_id,name);
    if archive.split('/').scan(String::new(),|prefix,part|{if !prefix.is_empty(){prefix.push('/');}prefix.push_str(part);Some(prefix.clone())}).any(|part|glob.is_match(part)){
        bail!("Selected file matches project exclusion");
    }
    if !p.extensions.is_empty()&&!source.extension().and_then(|s|s.to_str()).is_some_and(|ext|p.extensions.iter().any(|e|e.trim_start_matches('.').eq_ignore_ascii_case(ext))){bail!("Selected file does not match project extensions");}
    let entry=Entry{source,archive,bytes:file.bytes,sha256:Some(sha.clone())};
    if known.get(&entry.bytes).is_some_and(|h|h.contains(&sha)){bail!("Matching known content; review before adding");}
    // Compare each existing unknown-size bucket once per proposal, not
    // once per media file. Final recheck below binds the cached evidence.
    unknown_hashes(unknown_index,entry.bytes,unknown)?;
    if unknown[&entry.bytes].1.contains(&sha.to_ascii_lowercase()){bail!("Matching existing inventory content");}
    if paths.archives.contains(&entry.archive.to_ascii_lowercase())||paths.sources.contains(&media_match::path_key(&entry.source)){bail!("Existing inventory, declaration or historical manifest overlaps candidate");}
    let provenance=Provenance{entry:entry.clone(),settings:c.clone(),observation_id:id,parent_id:file.parent_id,file_id,
        remote_path:file.remote_path.clone(),modified,reviewed_utc_ms:evidence.reviewed_utc_ms,recovered:false,supersedes:None};
    Ok((evidence,refresh::Addition{entry,modified},provenance))
}
fn planned_additions(p:&crate::project::Project,initial:bool,media:&[refresh::Addition])->Result<Vec<refresh::Addition>>{
    let mut all=Vec::new();
    if initial{
        for entry in &p.inventory.as_ref().context("Missing initial inventory")?.files{
            progress::checkpoint()?;
            all.push(refresh::Addition{entry:entry.clone(),modified:refresh::file_stamp(entry)?});
        }
    }
    all.extend_from_slice(media);Ok(all)
}
/// Prepare and save a complete local scan before explicit provider requests.
pub fn save_initial_scan(project:&Path,rev:&str,mut draft:crate::project::Project)->Result<(String,Inventory)>{
    let (saved,actual)=crate::project::load_revision(project)?;
    if actual!=rev{bail!("Project changed; reopen before scanning");}
    let history=refresh::bound_history(&saved)?;
    for p in [&saved,&draft]{
        if p.plan.is_some()||!p.media_appended.is_empty()||!p.media_provenance.is_empty()||!p.media_relocations.is_empty()||!p.manual_archive.is_empty()||!p.prepared_images.is_empty()||!history.records.is_empty(){bail!("Initial source preparation requires a managed project without existing archive evidence");}
    }
    if draft.recording_history!=saved.recording_history{bail!("Recording journal link changed");}
    if draft.sources.is_empty()&&draft.media_connections.is_empty(){bail!("Select at least one source");}
    draft.inventory=None;draft.hash=true;draft.validate()?;
    let inventory=refresh::scan_selected(&draft.sources,&ScanOptions{extensions:draft.extensions.clone(),exclude:draft.exclusions.clone(),hash:true},&draft.source_selection)?;
    if !inventory.errors.is_empty(){bail!("Local scan incomplete: {} errors; previous saved inventory retained",inventory.errors.len());}
    progress::checkpoint()?;
    draft.inventory=Some(inventory.clone());let revision=crate::project::save_revision(project,rev,&draft)?;
    Ok((revision,inventory))
}
/// Prepare an initial mixed proposal from every file in the explicitly
/// selected, saved provider scopes. Never refresh a service implicitly or
/// silently skip unavailable, duplicate, or over-limit candidates.
#[derive(Clone)]
pub struct ReviewHold{
    pub selection:Selection,pub parent_id:u64,pub remote_path:String,pub bytes:u64,
    pub local_duplicates:usize,pub media_duplicates:usize,pub evidence:Option<media_match::MatchReport>,
    pub scope_issue:Option<String>,
}
#[derive(Clone)]
pub struct CombinedHold{pub revision:String,pub rows:Vec<ReviewHold>}
pub enum CombinedReview{Ready(Proposal),Held(CombinedHold)}
/// Explicitly exclude one reviewed file path within its API parent's scope.
/// No legacy scope conversion, source deletion, refresh or plan mutation.
pub fn exclude_held_file(project:&Path,rev:&str,row:&ReviewHold)->Result<String>{
    exclude_held_files(project,rev,std::slice::from_ref(row))
}
/// Validate every reviewed identity against the original revision and save
/// all requested exclusions together, or leave the project unchanged.
pub fn exclude_held_files(project:&Path,rev:&str,rows:&[ReviewHold])->Result<String>{
    if rows.is_empty()||rows.len()>MAX_BATCH{bail!("Select 1 to {MAX_BATCH} held files");}
    let (mut p,actual)=crate::project::load_revision(project)?;
    if actual!=rev||p.plan.is_some(){bail!("Saved initial project changed; repeat review");}
    let history=refresh::bound_history(&p)?;
    if !history.records.is_empty()||!p.media_appended.is_empty()||!p.media_provenance.is_empty()||!p.media_relocations.is_empty()||!p.manual_archive.is_empty()||!p.prepared_images.is_empty(){bail!("Initial conflict exclusions require a project without archive evidence");}
    let mut ordered=rows.to_vec();ordered.sort_by_key(|r|(r.selection.settings.instance.to_ascii_lowercase(),r.selection.observation_id,r.selection.file_id));
    let mut seen=HashSet::new();
    for row in &ordered{if !seen.insert((row.selection.settings.instance.to_ascii_lowercase(),row.selection.file_id)){bail!("Repeated exclusion identity");}}
    for group in ordered.chunk_by(|a,b|a.selection.settings.instance.eq_ignore_ascii_case(&b.selection.settings.instance)){
        progress::checkpoint()?;
        let first=&group[0].selection;
        if group.iter().any(|r|r.selection.settings!=first.settings||r.selection.observation_id!=first.observation_id){bail!("Inconsistent reviewed provider identity");}
        let view=inv::load(project,rev,&first.settings)?;
        if view.stale||view.identity_changed||view.snapshot_id!=Some(first.observation_id){bail!("Reviewed observation changed; repeat review");}
        let snapshot=view.snapshot.context("No reviewed observation")?;
        let by_id:HashMap<_,_>=snapshot.review.files.iter().map(|f|(f.file_id,f)).collect();
        let c=p.media_connections.iter_mut().find(|c|**c==first.settings).context("Saved connection changed")?;
        let mut rules=match &c.scope{
            crate::media::Scope::All=>crate::media::HierarchyRules::new(true),
            crate::media::Scope::Hierarchy(rules)=>rules.clone(),
            _=>bail!("Legacy scope retained; edit selection explicitly"),
        };
        for row in group{
            progress::checkpoint()?;
            let file=by_id.get(&row.selection.file_id).context("Reviewed file missing")?;
            if file.parent_id!=row.parent_id||file.remote_path!=row.remote_path||file.bytes!=row.bytes{bail!("Reviewed file identity changed");}
            if !rules.path_selected(row.parent_id,&row.remote_path){bail!("File is already excluded or shares a selected exclusion path");}
            rules.set_path(row.parent_id,&row.remote_path,false);
        }
        c.scope=rules.scope();c.validate()?;
        for row in group{if c.allows_file(row.parent_id,&row.remote_path)?{bail!("Exclusion did not take effect");}}
    }
    let selections:Vec<_>=ordered.into_iter().map(|r|r.selection).collect();
    progress::checkpoint()?;
    check_selections(project,rev,&selections)?;
    crate::project::save_revision(project,rev,&p)
}
pub fn propose_all_saved_scopes(project:&Path,rev:&str,shared:Option<&Path>)->Result<Proposal>{
    match review_all_saved_scopes(project,rev,shared)?{
        CombinedReview::Ready(p)=>Ok(p),
        CombinedReview::Held(h)=>bail!("Combined review held: {} media candidates need source or archive evidence review; no plan applied",h.rows.len()),
    }
}
pub fn review_all_saved_scopes(project:&Path,rev:&str,shared:Option<&Path>)->Result<CombinedReview>{
    let (p,actual)=crate::project::load_revision(project)?;
    if actual!=rev||p.plan.is_some(){bail!("Open a saved project without a plan before reviewing initial sources");}
    let history=refresh::bound_history(&p)?;
    // Validate the local inventory before storing any checksum review.
    let prepared=planning_base(p.clone(),&history)?;
    let mut local_hashes=HashMap::new();
    if let Some(local)=&prepared.inventory{for e in &local.files{progress::checkpoint()?;if let Some(h)=&e.sha256{*local_hashes.entry((e.bytes,h.to_ascii_lowercase())).or_insert(0usize)+=1;}}}
    drop(prepared);
    drop(history);
    // Keep compact references until the entire metadata set fits both limits.
    // A large provider scope is not cloned per file during preflight.
    let mut pending=Vec::new();
    let mut preflight=Vec::new();
    let mut total=0usize;let mut issue_count=0usize;let mut retained_bytes=0usize;let mut proposal_bytes=0usize;
    let mut transaction_bytes=0usize;let mut transaction_over_budget=false;
    let mut observations=Vec::new();
    let mut glob=GlobSetBuilder::new();
    for pat in &p.exclusions{glob.add(globset::GlobBuilder::new(&pat.replace('\\',"/")).case_insensitive(true).literal_separator(true).build()?);}
    let glob=glob.build()?;
    for c in &p.media_connections{
        progress::checkpoint()?;
        let view=inv::load(project,rev,c)?;
        if view.stale||view.identity_changed{bail!("Saved media observation is stale; explicitly check media changes first");}
        let id=view.snapshot_id.context("No saved observation for a selected service; explicitly check media changes first")?;
        let index=CandidateIndex::new(&view);
        let snapshot=view.snapshot.as_ref().context("No complete saved media observation")?;
        observations.push((c,id));
        let settings_bytes=serde_json::to_vec(c)?.len();
        let transaction_estimate=settings_estimate(c)?;
        for file in &snapshot.review.files{
            progress::checkpoint()?;
            total+=1;
            if total>MAX_PREFLIGHT{bail!("Metadata preflight exceeds {MAX_PREFLIGHT} files; narrow the selection. No partial result or plan was produced");}
            let file_issue=match file.state{
                crate::media_api::FileState::Unmapped=>Some("Unmapped: review provider path mappings"),
                crate::media_api::FileState::Unavailable=>Some("Unavailable: restore file or network access"),
                crate::media_api::FileState::SizeMismatch=>Some("Size mismatch: check server metadata and mapped file"),
                crate::media_api::FileState::Unsafe=>Some("Unsafe mapped path: review mapping; do not bypass path checks"),
                crate::media_api::FileState::Ready if file.modified.is_none()=>Some("Missing file timestamp: check source again"),
                _=>None,
            };
            let scope_issue=if let Some(reason)=file_issue{Some(reason.into())}
            else if index.changed.contains(&file.file_id){
                Some("Unresolved version or availability change; use version review or refine selection".to_owned())
            }else if !index.eligible(file.file_id,&file.remote_path){
                Some("Not an eligible baseline or new-file candidate".into())
            }else if !p.extensions.is_empty()&&!file.local_path.as_ref().and_then(|path|path.extension()).and_then(|ext|ext.to_str()).is_some_and(|ext|p.extensions.iter().any(|e|e.trim_start_matches('.').eq_ignore_ascii_case(ext))){
                Some("File extension does not match project filter".into())
            }else if let Some(name)=file.local_path.as_ref().and_then(|path|path.file_name()).and_then(|name|name.to_str()){
                let archive=format!("Media/{}/{}/{}/{}",c.instance,file.parent_id,file.file_id,name);
                archive.split('/').scan(String::new(),|prefix,part|{if !prefix.is_empty(){prefix.push('/');}prefix.push_str(part);Some(prefix.clone())}).find(|part|glob.is_match(part)).map(|part|format!("Project exclusion matches archive path: {part}"))
            }else{Some("Invalid mapped file name".into())};
            // Retain exact actionable issues even beyond the plan limit. Never
            // present a truncated hold list as complete. Count all metadata.
            if let Some(issue)=scope_issue{
                issue_count+=1;
                if issue_count<=MAX_METADATA_ISSUES{
                    charge_budget(&mut retained_bytes,settings_bytes.saturating_add(file.remote_path.len()).saturating_add(issue.len()).saturating_add(512),MAX_PREFLIGHT_DRAFT_BYTES)?;
                    preflight.push(ReviewHold{selection:Selection{settings:c.clone(),observation_id:id,file_id:file.file_id},parent_id:file.parent_id,remote_path:file.remote_path.clone(),bytes:file.bytes,local_duplicates:0,media_duplicates:0,evidence:None,scope_issue:Some(issue)});
                }
            }
            transaction_bytes=transaction_bytes.saturating_add(transaction_estimate);
            if total<=MAX_BATCH&&!transaction_over_budget{
                let estimate=file.remote_path.len().saturating_add(512);
                if transaction_bytes>MAX_TRANSACTION_DRAFT_BYTES||retained_bytes.saturating_add(estimate)>MAX_PREFLIGHT_DRAFT_BYTES{
                    transaction_over_budget=true;
                    pending.clear();retained_bytes=retained_bytes.saturating_sub(proposal_bytes);proposal_bytes=0;
                }else{
                    proposal_bytes=proposal_bytes.saturating_add(estimate);
                    charge_budget(&mut retained_bytes,estimate,MAX_PREFLIGHT_DRAFT_BYTES)?;
                    pending.push((c,id,file.file_id,file.parent_id,file.remote_path.clone()));
                }
            }else if total==MAX_BATCH+1{
                // No proposal can be produced for this selection. Release
                // the retained proposal rows; continue metadata checks only.
                pending.clear();retained_bytes=retained_bytes.saturating_sub(proposal_bytes);proposal_bytes=0;
            }
        }
    }
    if total==0{bail!("No selected media files in saved observations");}
    // Include even empty providers in the exact revision/observation recheck.
    for (c,id) in observations{
        progress::checkpoint()?;
        let view=inv::load(project,rev,c)?;
        if view.stale||view.identity_changed||view.snapshot_id!=Some(id){bail!("Media observation changed during metadata preflight");}
    }
    if issue_count>MAX_METADATA_ISSUES{bail!("{issue_count} metadata issues among {total} files exceed the {MAX_METADATA_ISSUES} issue-detail limit; refine the selection. No partial result or plan was produced");}
    if !preflight.is_empty(){
        return Ok(CombinedReview::Held(CombinedHold{revision:rev.into(),rows:preflight}));
    }
    if total>MAX_BATCH{bail!("{total} files passed metadata preflight, exceeding the {MAX_BATCH} checksum/plan transaction limit. Narrow the selection; no candidates were silently omitted and no plan was applied");}
    if transaction_over_budget{bail!("All {total} files passed metadata preflight, but the complete transaction exceeds the retained-draft estimate; narrow selection. No plan was applied");}
    if pending.len()!=total{bail!("Incomplete metadata selection");}
    let mut selections=Vec::with_capacity(total);let mut metadata=HashMap::with_capacity(total);
    for (c,id,file_id,parent_id,remote_path) in pending{
        progress::checkpoint()?;
        metadata.insert((c.instance.to_ascii_lowercase(),file_id),(parent_id,remote_path));
        selections.push(Selection{settings:c.clone(),observation_id:id,file_id});
    }
    drop(p);
    #[cfg(test)] let review_started=std::time::Instant::now();
    let reviewed=review_selections(project,rev,&selections,shared)?;
    #[cfg(test)] if total==MAX_BATCH{println!("FULL_BATCH_STAGE stage=checksum_review_and_store elapsed_ms={}",review_started.elapsed().as_millis());}
    #[cfg(test)] let duplicate_started=std::time::Instant::now();
    selections.sort_by_cached_key(|s|(s.settings.instance.to_ascii_lowercase(),s.observation_id,s.file_id));
    if reviewed.len()!=selections.len(){bail!("Incomplete combined review");}
    // The local content index was captured before retaining media review rows.
    let mut media_hashes=HashMap::new();
    for (bytes,report) in &reviewed{*media_hashes.entry((*bytes,report.sha256.to_ascii_lowercase())).or_insert(0usize)+=1;}
    let mut rows=Vec::new();
    for (selection,(bytes,evidence)) in selections.iter().zip(reviewed){
        if selection.file_id!=evidence.file_id{bail!("Combined review identity mismatch");}
        let key=(bytes,evidence.sha256.to_ascii_lowercase());
        let local_duplicates=local_hashes.get(&key).copied().unwrap_or(0);
        let media_duplicates=media_hashes.get(&key).copied().unwrap_or(0).saturating_sub(1);
        let (parent_id,remote_path)=metadata.remove(&(selection.settings.instance.to_ascii_lowercase(),selection.file_id)).context("Reviewed source missing")?;
        if local_duplicates>0||media_duplicates>0||!eligible(&evidence){
            rows.push(ReviewHold{selection:selection.clone(),parent_id,remote_path,bytes,local_duplicates,media_duplicates,evidence:Some(evidence),scope_issue:None});
        }
    }
    if !rows.is_empty(){return Ok(CombinedReview::Held(CombinedHold{revision:rev.into(),rows}));}
    drop((metadata,local_hashes,media_hashes));
    #[cfg(test)] if total==MAX_BATCH{println!("FULL_BATCH_STAGE stage=duplicate_summary elapsed_ms={}",duplicate_started.elapsed().as_millis());}
    #[cfg(test)] let proposal_started=std::time::Instant::now();
    let proposal=propose_selections_inner(project,rev,std::borrow::Cow::Owned(selections))?;
    #[cfg(test)] if total==MAX_BATCH{println!("FULL_BATCH_STAGE stage=proposal_revalidation_and_plan elapsed_ms={}",proposal_started.elapsed().as_millis());}
    Ok(CombinedReview::Ready(proposal))
}

pub fn review_selections(project:&Path,rev:&str,selections:&[Selection],shared:Option<&Path>)->Result<Vec<(u64,media_match::MatchReport)>>{
    if selections.is_empty()||selections.len()>MAX_BATCH{bail!("Select 1 to {MAX_BATCH} media candidates");}
    selection_budget(selections)?;
    // Sort references, not copies of potentially large provider scopes.
    let mut ordered:Vec<_>=selections.iter().collect();ordered.sort_by_cached_key(|s|(s.settings.instance.to_ascii_lowercase(),s.observation_id,s.file_id));
    let mut seen=HashSet::new();
    for s in &ordered{if !seen.insert((s.settings.instance.to_ascii_lowercase(),s.file_id)){bail!("Repeated candidate ID");}}
    drop(seen);
    let mut reviewed=Vec::with_capacity(ordered.len());
    for group in ordered.chunk_by(|a,b|a.settings.instance.eq_ignore_ascii_case(&b.settings.instance)&&a.observation_id==b.observation_id){
        let first=&group[0];
        if group.iter().any(|s|s.settings!=first.settings){bail!("Inconsistent provider selection");}
        let files:Vec<_>=group.iter().map(|s|s.file_id).collect();
        let view=inv::load(project,rev,&first.settings)?;
        if view.stale||view.snapshot_id!=Some(first.observation_id){bail!("Media observation changed");}
        let snapshot=view.snapshot.context("No saved observation")?;
        let sizes:HashMap<_,_>=snapshot.review.files.iter().map(|f|(f.file_id,f.bytes)).collect();
        // The next review loads and validates its own complete observation.
        drop(snapshot);
        for e in inv::review_batch_and_store(project,rev,&first.settings,first.observation_id,&files,shared)?{
            reviewed.push((*sizes.get(&e.report.file_id).context("Reviewed candidate missing")?,e.report));
        }
    }
    check_selections(project,rev,selections)?;Ok(reviewed)
}
pub fn propose(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,file_id:u64)->Result<Proposal>{
    propose_batch(project,rev,c,id,&[file_id])
}
pub fn propose_batch(project:&Path,rev:&str,c:&ConnectionSettings,id:i64,files:&[u64])->Result<Proposal>{
    if files.is_empty()||files.len()>MAX_BATCH{bail!("Select 1 to {MAX_BATCH} media candidates");}
    // Check the retained settings estimate once before cloning a large scope per file.
    let estimate=settings_estimate(c)?;
    let mut used=0usize;
    charge_budget(&mut used,estimate.saturating_mul(files.len()),MAX_TRANSACTION_DRAFT_BYTES)?;
    let selections=files.iter().map(|&file_id|Selection{settings:c.clone(),observation_id:id,file_id}).collect::<Vec<_>>();
    propose_selections_inner(project,rev,std::borrow::Cow::Owned(selections))
}
pub fn propose_selections(project:&Path,rev:&str,selections:&[Selection])->Result<Proposal>{
    propose_selections_inner(project,rev,std::borrow::Cow::Borrowed(selections))
}
fn propose_selections_inner(project:&Path,rev:&str,selections:std::borrow::Cow<'_,[Selection]>)->Result<Proposal>{
    if selections.is_empty()||selections.len()>MAX_BATCH{bail!("Select 1 to {MAX_BATCH} media candidates");}
    selection_budget(&selections)?;
    // Owned callers transfer their selections; borrowed callers retain
    // the previous budget-before-clone and exact validation behavior.
    let mut ordered=selections.into_owned();
    ordered.sort_by_cached_key(|s|(s.settings.instance.to_ascii_lowercase(),s.observation_id,s.file_id));
    let mut identities=HashSet::new();
    for s in &ordered{if !identities.insert((s.settings.instance.to_ascii_lowercase(),s.file_id)){bail!("Repeated candidate ID");}}
    drop(identities);
    let (saved,actual)=crate::project::load_revision(project)?;
    if actual!=rev{bail!("Project changed; reopen and review");}
    let initial=saved.plan.is_none();
    let history=refresh::bound_history(&saved)?;
    let p=planning_base(saved,&history)?;
    let mut evidence=Vec::with_capacity(ordered.len());let mut additions=Vec::with_capacity(ordered.len());let mut provenance=Vec::with_capacity(ordered.len());
    let mut paths=HashSet::new();let mut hashes=HashSet::new();let mut names=HashSet::new();
    let mut physical=HashSet::new();
    let known=refresh::known_hashes(&p,&history);
    let existing=existing_paths(&p,&history)?;let unknown_index=unknown_entries(&p)?;let mut unknown=UnknownHashes::new();
    let accepted:HashSet<_>=p.media_provenance.iter().map(|pr|(pr.settings.instance.to_ascii_lowercase(),pr.file_id)).collect();
    let mut glob=GlobSetBuilder::new();
    for pat in &p.exclusions{glob.add(globset::GlobBuilder::new(&pat.replace('\\',"/")).case_insensitive(true).literal_separator(true).build()?);}
    let glob=glob.build()?;
    for group in ordered.chunk_by(|a,b|a.settings.instance.eq_ignore_ascii_case(&b.settings.instance)&&a.observation_id==b.observation_id){
        let first=&group[0];
        if group.iter().any(|s|s.settings!=first.settings){bail!("Inconsistent provider selection");}
        let files:Vec<_>=group.iter().map(|s|s.file_id).collect();
        let view=inv::load(project,rev,&first.settings)?;
        if view.stale||view.snapshot_id!=Some(first.observation_id){bail!("Refresh media inventory first");}
        let index=CandidateIndex::new(&view);
        let snapshot=view.snapshot.as_ref().context("No saved observation")?;
        let by_id:HashMap<_,_>=snapshot.review.files.iter().map(|f|(f.file_id,f)).collect();
        let receipts=inv::saved_evidence_many(project,rev,&first.settings,first.observation_id,&files)?;
        let mut batches:std::collections::BTreeMap<Option<PathBuf>,Vec<u64>>=Default::default();
        for e in &receipts{batches.entry(e.shared.clone()).or_default().push(e.report.file_id);}
        let mut reports=HashMap::new();
        for (shared,ids) in batches{
            for report in media_match::inspect_many(project,rev,&first.settings,first.observation_id,&ids,shared.as_deref())?{reports.insert(report.file_id,report);}
        }
        for (s,receipt) in group.iter().zip(receipts){
        progress::checkpoint()?;progress::report("Reviewing selected candidates",additions.len() as u64,Some(ordered.len() as u64),progress::Unit::Files);
        let file=*by_id.get(&s.file_id).context("Selected file absent")?;
        let fresh=reports.remove(&s.file_id).context("Missing fresh review")?;
        let (e,a,pr)=candidate(&s.settings,s.observation_id,file,&view,&index,&accepted,&glob,receipt,fresh,&p,&existing,&known,&unknown_index,&mut unknown)?;
        if let Some(identity)=media_match::file_identity(&a.entry.source)?{if !physical.insert(identity){bail!("Selected batch aliases the same physical file");}}
        if !paths.insert(media_match::path_key(&a.entry.source))||!hashes.insert((a.entry.bytes,e.report.sha256.clone()))||!names.insert(a.entry.archive.to_lowercase()){
            bail!("Selected batch contains overlapping paths or duplicate content");
        }
        evidence.push(e);additions.push(a);provenance.push(pr);
        }
    }
    progress::checkpoint()?;
    if existing_paths(&p,&history)?!=existing{bail!("Existing source path identity changed during review");}
    for (size,(rows,_)) in &unknown{for (path,stamp,hash) in rows{
        progress::checkpoint()?;
        let entry=Entry{source:path.clone(),archive:String::new(),bytes:*size,sha256:None};
        if refresh::file_stamp(&entry)?!=*stamp||digest_stage(path,"Rechecking existing inventory content",*size)?!=*hash||refresh::file_stamp(&entry)?!=*stamp{bail!("Existing content changed during batch review");}
    }}
    // All duplicate and existing-source checks are complete. Release
    // indexes before constructing the plan and rereading the project.
    drop((paths,hashes,names,physical,known,existing,unknown_index,unknown,accepted,glob));
    let (new_discs,unassigned)=refresh::append_plan(project,&p,&history,&planned_additions(&p,initial,&additions)?)?;
    drop((p,history));
    if crate::project::load_revision(project)?.1!=rev{bail!("Project changed during proposal");}
    check_selections(project,rev,&ordered)?;
    let first=&ordered[0];
    Ok(Proposal{revision:rev.into(),settings:first.settings.clone(),observation_id:first.observation_id,file_ids:ordered.iter().map(|s|s.file_id).collect(),selections:ordered,evidence,additions,provenance,new_discs,unassigned,initial})
}
fn check_selections(project:&Path,rev:&str,selections:&[Selection])->Result<()>{
    let mut checked=HashSet::new();
    for s in selections{
        if checked.insert((s.settings.instance.to_ascii_lowercase(),s.observation_id)){
            let view=inv::load(project,rev,&s.settings)?;
            if view.stale||view.snapshot_id!=Some(s.observation_id){bail!("Media observation changed before apply");}
        }
    }
    Ok(())
}
pub fn apply(project:&Path,proposal:&Proposal)->Result<String>{
    apply_inner(project,std::borrow::Cow::Borrowed(proposal))
}
/// Consume an explicitly approved GUI proposal. After complete equality
/// verification, release its redundant owned copies before reconstructing.
pub fn apply_owned(project:&Path,proposal:Proposal)->Result<String>{
    apply_inner(project,std::borrow::Cow::Owned(proposal))
}
fn apply_inner(project:&Path,proposal:std::borrow::Cow<'_,Proposal>)->Result<String>{
    progress::checkpoint()?;
    #[cfg(test)] let validation_started=std::time::Instant::now();
    let current=propose_selections(project,&proposal.revision,&proposal.selections)?;
    #[cfg(test)] let full_batch=current.selections.len()==MAX_BATCH;
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=apply_proposal_revalidation elapsed_ms={}",validation_started.elapsed().as_millis());}
    #[cfg(test)] let commit_started=std::time::Instant::now();
    if current.evidence!=proposal.evidence||current.additions!=proposal.additions||current.provenance!=proposal.provenance||current.initial!=proposal.initial||
        current.new_discs!=proposal.new_discs||current.unassigned!=proposal.unassigned{bail!("Reviewed proposal changed; repeat review");}
    // The fresh proposal has been compared in full. It retains the
    // same validated selection identities and exact preview assignments.
    // Release the approved owned proposal and unused fresh evidence.
    drop(proposal);
    let Proposal{additions,provenance,initial,revision,settings,observation_id:_,file_ids,selections,evidence,new_discs,unassigned:preview_unassigned}=current;
    drop((settings,file_ids,evidence));
    let (saved,rev)=crate::project::load_revision(project)?;
    if rev!=revision{bail!("Project changed");}
    let history=refresh::bound_history(&saved)?;
    let mut p=planning_base(saved,&history)?;
    let (discs,unassigned)=refresh::append_plan(project,&p,&history,&planned_additions(&p,initial,&additions)?)?;
    if discs!=new_discs||unassigned!=preview_unassigned{bail!("Plan delta changed");}
    drop((new_discs,preview_unassigned));
    let known=refresh::known_hashes(&p,&history);
    for a in &additions{
        progress::checkpoint()?;
        if refresh::file_stamp(&a.entry)?!=a.modified{bail!("Candidate changed");}
        if known.get(&a.entry.bytes).is_some_and(|h|h.contains(a.entry.sha256.as_ref().unwrap())){bail!("New matching known content; repeat review");}
    }
    drop((known,history));
    check_selections(project,&rev,&selections)?;
    drop(selections);
    let inventory=p.inventory.as_mut().context("Missing inventory")?;
    for a in additions{progress::checkpoint()?;p.media_appended.push(a.entry.clone());inventory.files.push(a.entry);}
    p.media_provenance.extend(provenance);
    sort_entries(&mut inventory.files);
    let plan=p.plan.as_mut().context("Missing plan")?;
    plan.discs.extend(discs);plan.oversized.extend(unassigned);
    p.validate()?;progress::checkpoint()?;
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=apply_reconstruct_and_validate elapsed_ms={}",commit_started.elapsed().as_millis());}
    #[cfg(test)] let save_started=std::time::Instant::now();
    let result=crate::project::save_revision(project,&rev,&p);
    #[cfg(test)] if full_batch{println!("FULL_BATCH_STAGE stage=apply_save_revision elapsed_ms={}",save_started.elapsed().as_millis());}
    result
}

#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub struct Relocation{pub original:Entry,pub replacement:Entry,pub observed:Provenance}
pub fn active_entries(entries:&[Entry],relocations:&[Relocation])->Result<Vec<Entry>>{
    let mut active=entries.to_vec();
    for r in relocations{
        if r.original.archive!=r.replacement.archive||r.original.bytes!=r.replacement.bytes||
            r.original.sha256!=r.replacement.sha256||r.original.source==r.replacement.source||
            r.observed.entry!=r.replacement||r.original.sha256.is_none(){bail!("Invalid media relocation evidence");}
        let index=active.iter().position(|e|e==&r.original).context("Relocation source is not active")?;
        if active.iter().enumerate().any(|(i,e)|i!=index&&media_match::path_key(&e.source)==media_match::path_key(&r.replacement.source)){bail!("Relocation aliases another accepted source");}
        active[index]=r.replacement.clone();
    }
    Ok(active)
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum VersionState{Untracked,LegacyAssociation,ExactContent,RelocatedContent,ChangedContent,DifferentIdentity,Ambiguous,Unavailable,MissingObservation}
#[derive(Clone,Debug)]
pub struct VersionReview{pub state:VersionState,pub file_id:u64,pub prior_archives:Vec<String>,pub sha256:String}
/// Reconciliation is review only. The legacy association can be bound
/// explicitly when exactly one saved legacy entry has matching path/content.
pub fn review_version(project:&Path,rev:&str,s:&Selection,shared:Option<&Path>)->Result<VersionReview>{
    let (p,actual)=crate::project::load_revision(project)?;if actual!=rev{bail!("Project changed");}
    let view=inv::load(project,rev,&s.settings)?;
    if view.stale||view.snapshot_id!=Some(s.observation_id){bail!("Observation changed");}
    let snapshot=view.snapshot.context("Missing observation")?;
    let state=match snapshot.review.files.iter().find(|f|f.file_id==s.file_id){
        None=>Some(VersionState::MissingObservation),
        Some(f) if f.state!=crate::media_api::FileState::Ready||f.modified.is_none()=>Some(VersionState::Unavailable),
        _=>None,
    };
    if let Some(state)=state{
        let prior_archives=p.media_provenance.iter().filter(|pr|pr.settings.instance.eq_ignore_ascii_case(&s.settings.instance)&&pr.file_id==s.file_id).map(|pr|pr.entry.archive.clone()).collect();
        return Ok(VersionReview{state,file_id:s.file_id,prior_archives,sha256:String::new()});
    }
    let receipt=inv::review_and_store(project,rev,&s.settings,s.observation_id,s.file_id,shared)?;
    version_from_receipt(project,rev,s,&receipt)
}
fn version_from_receipt(project:&Path,rev:&str,s:&Selection,receipt:&inv::SavedEvidence)->Result<VersionReview>{
    let (p,actual)=crate::project::load_revision(project)?;if actual!=rev{bail!("Project changed");}
    let view=inv::load(project,rev,&s.settings)?;
    if view.stale||view.snapshot_id!=Some(s.observation_id){bail!("Observation changed");}
    let snapshot=view.snapshot.context("Missing observation")?;
    let f=snapshot.review.files.iter().find(|f|f.file_id==s.file_id).context("File absent")?;
    let (local,_)=media_match::checked_file(f)?;
    let hash=&receipt.report.sha256;
    let same_content=|e:&Entry|e.bytes==f.bytes&&e.sha256.as_ref().is_some_and(|h|h.eq_ignore_ascii_case(hash));
    let same_path=|e:&Entry|media_match::path_key(&e.source)==media_match::path_key(&local);
    let active=active_entries(&p.media_appended,&p.media_relocations)?;
    let all=p.media_provenance.iter().chain(p.media_relocations.iter().map(|r|&r.observed))
        .filter(|pr|pr.settings.instance.eq_ignore_ascii_case(&s.settings.instance)&&active.contains(&pr.entry)).collect::<Vec<_>>();
    let mut identity:Vec<_>=all.iter().copied().filter(|pr|pr.file_id==s.file_id).collect();
    let mut ambiguous_replacement=false;
    if identity.is_empty(){
        let links=view.historical.iter().filter(|e|e.change.after_id==Some(s.file_id)&&e.change.before_id.is_some_and(|id|id!=s.file_id)).collect::<Vec<_>>();
        if !links.is_empty(){
            if links.len()!=1||links[0].change.kind!=inv::Kind::PossibleUpgrade{ambiguous_replacement=true;}
            else{
                let link=links[0];let old_id=link.change.before_id.unwrap();
                let conflict=view.historical.iter().any(|e|e.observation_id>=link.observation_id&&
                    e.observation_id!=link.observation_id&&e.change.kind==inv::Kind::IdentityConflict&&
                    (e.change.before_id==Some(old_id)||e.change.after_id==Some(s.file_id)));
                if conflict||snapshot.review.files.iter().any(|v|v.file_id==old_id){ambiguous_replacement=true;}
                else{
                    identity=all.iter().copied().filter(|pr|pr.file_id==old_id&&pr.settings==s.settings&&pr.parent_id==f.parent_id&&pr.observation_id<link.observation_id).collect();
                    if identity.is_empty(){ambiguous_replacement=true;}
                }
            }
        }
    }
    identity.sort_by_key(|pr|pr.observation_id);
    let legacy:Vec<_>=p.media_appended.iter().filter(|e|!p.media_provenance.iter().any(|pr|&pr.entry==*e)&&same_path(e)&&same_content(e)).collect();
    let mut prior=Vec::new();
    let state=if ambiguous_replacement||legacy.len()>1||(!identity.is_empty()&&!legacy.is_empty())||
        (identity.len()>1&&identity[identity.len()-1].observation_id==identity[identity.len()-2].observation_id){VersionState::Ambiguous}
    else if let Some(pr)=identity.last(){
        prior.push(pr.entry.archive.clone());
        if pr.settings!=s.settings||pr.parent_id!=f.parent_id{VersionState::DifferentIdentity}
        else if !same_content(&pr.entry){VersionState::ChangedContent}
        else if !same_path(&pr.entry)||pr.remote_path!=f.remote_path{VersionState::RelocatedContent}
        else{VersionState::ExactContent}
    }else if let Some(e)=legacy.first(){prior.push(e.archive.clone());VersionState::LegacyAssociation}
    else{VersionState::Untracked};
    Ok(VersionReview{state,file_id:s.file_id,prior_archives:prior,sha256:hash.clone()})
}
pub fn bind_legacy(project:&Path,rev:&str,s:&Selection)->Result<String>{
    let receipt=inv::saved_evidence(project,rev,&s.settings,s.observation_id,s.file_id)?;
    let fresh=media_match::inspect(project,rev,&s.settings,s.observation_id,s.file_id,receipt.shared.as_deref())?;
    if fresh!=receipt.report{bail!("Legacy review changed; repeat review");}
    let reviewed=version_from_receipt(project,rev,s,&receipt)?;
    if reviewed.state!=VersionState::LegacyAssociation||reviewed.prior_archives.len()!=1{bail!("No unique legacy association");}
    let (mut p,actual)=crate::project::load_revision(project)?;if actual!=rev{bail!("Project changed");}
    let entry=p.media_appended.iter().find(|e|e.archive==reviewed.prior_archives[0]).context("Legacy entry absent")?.clone();
    let view=inv::load(project,rev,&s.settings)?;
    if view.stale||view.snapshot_id!=Some(s.observation_id){bail!("Observation changed");}
    let snapshot=view.snapshot.context("Missing observation")?;
    let f=snapshot.review.files.iter().find(|f|f.file_id==s.file_id).context("File absent")?;
    let (_,modified)=media_match::checked_file(f)?;
    p.media_provenance.push(Provenance{entry,settings:s.settings.clone(),observation_id:s.observation_id,parent_id:f.parent_id,file_id:s.file_id,remote_path:f.remote_path.clone(),modified,reviewed_utc_ms:receipt.reviewed_utc_ms,recovered:true,supersedes:None});
    crate::project::save_revision(project,rev,&p)
}

#[derive(Clone)]
pub struct VersionProposal{pub revision:String,pub selection:Selection,pub receipt:inv::SavedEvidence,pub prior:Entry,pub next:Entry,pub observed:Provenance,pub relocate:bool,pub new_discs:Vec<Disc>,pub unassigned:Vec<Entry>}
pub fn propose_version(project:&Path,rev:&str,s:&Selection)->Result<VersionProposal>{
    let receipt=inv::saved_evidence(project,rev,&s.settings,s.observation_id,s.file_id)?;
    let fresh=media_match::inspect(project,rev,&s.settings,s.observation_id,s.file_id,receipt.shared.as_deref())?;
    if fresh!=receipt.report{bail!("Version evidence changed; repeat review");}
    let reviewed=version_from_receipt(project,rev,s,&receipt)?;
    let relocate=reviewed.state==VersionState::RelocatedContent;
    if !relocate&&reviewed.state!=VersionState::ChangedContent{bail!("Only reviewed relocation or changed content may be proposed");}
    let (p,actual)=crate::project::load_revision(project)?;if actual!=rev{bail!("Project changed");}
    let history=refresh::bound_history(&p)?;
    let active=active_entries(&p.media_appended,&p.media_relocations)?;
    let prior=active.iter().find(|e|reviewed.prior_archives.contains(&e.archive)).context("Prior version missing")?.clone();
    let view=inv::load(project,rev,&s.settings)?;
    if view.stale||view.snapshot_id!=Some(s.observation_id){bail!("Observation changed");}
    let snapshot=view.snapshot.context("Missing observation")?;
    let f=snapshot.review.files.iter().find(|f|f.file_id==s.file_id).context("File absent")?;
    let (source,modified)=media_match::checked_file(f)?;
    if media_match::path_key(&prior.source)==media_match::path_key(&source){
        bail!("Same-path version replacement is held: preserve the original source or use separately reviewed historical recovery");
    }
    if fresh.folder_overlap||fresh.other_mapping_overlap||fresh.planned_overlap||fresh.same_snapshot_alias||fresh.unresolved_roots!=0{
        bail!("Version source overlap requires separate reconciliation");
    }
    let inv=p.inventory.as_ref().context("Missing inventory")?;
    if inv.files.iter().any(|e|media_match::path_key(&e.source)==media_match::path_key(&source)){bail!("Version source overlaps existing inventory");}
    let (next,new_discs,unassigned)=if relocate{
        if !crate::manual_archive::editable_pending(project,&p)?.contains(&prior)||p.manual_archive.iter().any(|m|m.entry.archive.eq_ignore_ascii_case(&prior.archive)){
            bail!("Only an unlocked, unprepared, unrecorded pending assignment can relocate");
        }
        // Historical or prepared overlap is not editable, even when another
        // disc identity has a matching path or checksum.
        if history.records.iter().filter_map(|r|r.manifest.as_ref()).flat_map(|m|&m.files).any(|e|e.archive.eq_ignore_ascii_case(&prior.archive)||e.source==prior.source){bail!("Historical manifest protects prior source");}
        let mut next=prior.clone();next.source=source;
        (next,vec![],vec![])
    }else{
        if !eligible(&fresh){bail!("New version matches existing archive evidence or overlaps sources");}
        // Preserve the original version at its original source. If it cannot
        // still be read, only verified full readback evidence permits append.
        let archived=history.records.iter().filter(|r|r.job.state=="written_unverified"&&r.job.verification_status.as_deref()==Some("content_verified"))
            .filter_map(|r|r.manifest.as_ref()).flat_map(|m|&m.files).any(|e|e.archive==prior.archive&&e.bytes==prior.bytes&&prior.sha256.as_ref()==Some(&e.sha256));
        if !archived{
            let stamp=refresh::file_stamp(&prior)?;
            if digest_stage(&prior.source,"Checking prior version",prior.bytes)?!=*prior.sha256.as_ref().context("Prior checksum missing")?||refresh::file_stamp(&prior)?!=stamp{bail!("Prior version is not preserved; resolve before appending upgrade");}
        }
        if refresh::known_hashes(&p,&history).get(&f.bytes).is_some_and(|h|h.contains(&fresh.sha256)){bail!("Matching known content");}
        for e in &inv.files{if e.bytes==f.bytes&&e.sha256.is_none(){let before=refresh::file_stamp(e)?;let hash=digest_stage(&e.source,"Checking existing content",e.bytes)?;if refresh::file_stamp(e)?!=before||hash==fresh.sha256{bail!("Existing content conflict");}}}
        let name=source.file_name().and_then(|v|v.to_str()).context("Invalid file name")?;
        let archive=format!("Media/{}/{}/{}/Versions/{}/{}",s.settings.instance,f.parent_id,f.file_id,fresh.sha256,name);
        if !p.extensions.is_empty()&&!source.extension().and_then(|x|x.to_str()).is_some_and(|ext|p.extensions.iter().any(|x|x.trim_start_matches('.').eq_ignore_ascii_case(ext))){bail!("Version excluded by extension");}
        let mut glob=GlobSetBuilder::new();for pat in &p.exclusions{glob.add(globset::GlobBuilder::new(&pat.replace('\\',"/")).case_insensitive(true).literal_separator(true).build()?);}
        let glob=glob.build()?;
        if archive.split('/').scan(String::new(),|prefix,part|{if !prefix.is_empty(){prefix.push('/');}prefix.push_str(part);Some(prefix.clone())}).any(|part|glob.is_match(part)){bail!("Version excluded by project rules");}
        if inv.files.iter().any(|e|e.archive.eq_ignore_ascii_case(&archive)){bail!("Version archive path already exists");}
        let next=Entry{source,archive,bytes:f.bytes,sha256:Some(fresh.sha256.clone())};
        let (discs,unassigned)=refresh::append_plan(project,&p,&history,&[refresh::Addition{entry:next.clone(),modified}])?;
        (next,discs,unassigned)
    };
    let observed=Provenance{entry:next.clone(),settings:s.settings.clone(),observation_id:s.observation_id,parent_id:f.parent_id,file_id:f.file_id,
        remote_path:f.remote_path.clone(),modified,reviewed_utc_ms:receipt.reviewed_utc_ms,recovered:false,supersedes:Some(prior.archive.clone())};
    Ok(VersionProposal{revision:rev.into(),selection:s.clone(),receipt,prior,next,observed,relocate,new_discs,unassigned})
}
pub fn apply_version(project:&Path,proposal:&VersionProposal)->Result<String>{
    progress::checkpoint()?;
    let current=propose_version(project,&proposal.revision,&proposal.selection)?;
    if current.receipt!=proposal.receipt||current.prior!=proposal.prior||current.next!=proposal.next||current.observed!=proposal.observed||current.relocate!=proposal.relocate||
        serde_json::to_value((&current.new_discs,&current.unassigned))?!=serde_json::to_value((&proposal.new_discs,&proposal.unassigned))?{bail!("Version proposal changed; repeat review");}
    let (mut p,rev)=crate::project::load_revision(project)?;if rev!=proposal.revision{bail!("Project changed");}
    check_selections(project,&rev,std::slice::from_ref(&proposal.selection))?;
    progress::checkpoint()?;
    if refresh::file_stamp(&current.next)?!=current.observed.modified{bail!("Version source changed");}
    let hash=digest_stage(&current.next.source,"Revalidating reviewed version content",current.next.bytes)?;
    if refresh::file_stamp(&current.next)?!=current.observed.modified||!current.next.sha256.as_ref().is_some_and(|expected|expected.eq_ignore_ascii_case(&hash)){bail!("Version source content changed; repeat review");}
    let inventory=p.inventory.as_mut().context("Missing inventory")?;let plan=p.plan.as_mut().context("Missing plan")?;
    if current.relocate{
        let entry=inventory.files.iter_mut().find(|e|**e==current.prior).context("Original entry absent")?;*entry=current.next.clone();
        let entry=plan.discs.iter_mut().flat_map(|d|&mut d.files).chain(&mut plan.oversized).find(|e|**e==current.prior).context("Original assignment absent")?;*entry=current.next.clone();
        p.media_relocations.push(Relocation{original:current.prior,replacement:current.next,observed:current.observed});
    }else{
        inventory.files.push(current.next.clone());sort_entries(&mut inventory.files);
        p.media_appended.push(current.next);p.media_provenance.push(current.observed);
        plan.discs.extend(current.new_discs);plan.oversized.extend(current.unassigned);
    }
    progress::checkpoint()?;
    crate::project::save_revision(project,&rev,&p)
}

/// Reconstruct a folder scan without dropping, rehashing or replacing accepted
/// media entries. When a plan exists, keep the exact previous inventory rows
/// and assignments; additions/changes require the separate refresh workflow.
pub fn reconstruct(saved:&Inventory,folder:Inventory,media:&[Entry])->Result<Inventory>{
    if !folder.errors.is_empty(){bail!("Folder scan incomplete; retain previous mixed inventory");}
    let mut source=HashSet::new();let mut names=HashSet::new();
    for f in &folder.files{
        if !source.insert(media_match::path_key(&f.source))||!names.insert(f.archive.to_lowercase()){bail!("Duplicate folder source identity");}
    }
    let mut combined=folder;
    for f in media{
        if !saved.files.contains(f){bail!("Saved media provenance absent from inventory");}
        if !source.insert(media_match::path_key(&f.source))||!names.insert(f.archive.to_lowercase()){bail!("Folder and accepted media sources overlap; retain original inventory");}
        combined.files.push(f.clone());
    }
    sort_entries(&mut combined.files);Ok(combined)
}
pub fn preserve_planned_inventory(saved:&Inventory,mixed:Inventory)->Result<Inventory>{
    // Scan is diagnostic only for a planned project. No changed/deleted row
    // may replace a protected assignment; only exact metadata-compatible rows
    // can clear the stale scan status. Preserve existing digest metadata.
    let index:HashMap<_,_>=saved.files.iter().map(|f|(&f.archive,f)).collect();
    if mixed.files.len()!=saved.files.len()||mixed.files.iter().any(|f|!index.get(&f.archive).is_some_and(|e|
        e.source==f.source&&e.bytes==f.bytes&&match (&e.sha256,&f.sha256){(Some(a),Some(b))=>a==b,_=>true})){
        bail!("Mixed scan differs from saved plan; retain original inventory and use reviewed refresh");
    }
    Ok(saved.clone())
}
#[cfg(test)]
mod tests{
    use super::*;
    use crate::{media::{Service,Mapping},media_api::{MediaFile,FileState,Review,Version}};
    #[test]fn approved_append_preserves_locked_plan_and_rejects_stale_proposal(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let old=root.join("old");let new=root.join("new");std::fs::create_dir(&old).unwrap();std::fs::create_dir(&new).unwrap();
        std::fs::write(old.join("old.bin"),b"old").unwrap();let path=new.join("new.bin");std::fs::write(&path,b"new").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:new}]};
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
        assert_eq!(proposal.new_discs.len(),1);
        let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trigger=flag.clone();
        let cancelled=progress::scoped(move|event|{
            if event.stage=="Reviewing selected candidates"{trigger.store(true,std::sync::atomic::Ordering::Relaxed);}
        },||progress::cancellable(flag,||apply(&project,&proposal)));
        assert!(cancelled.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(std::fs::read(&project).unwrap(),before);
        assert_eq!(inv::load(&project,&rev,&c).unwrap().snapshot_id,Some(id));
        let mut tampered=proposal.clone();tampered.new_discs[0].locked=!tampered.new_discs[0].locked;
        assert!(apply_owned(&project,tampered).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        apply_owned(&project,proposal.clone()).unwrap();
        let (mut p,latest)=crate::project::load_revision(&project).unwrap();assert_eq!(p.media_appended.len(),1);
        let plan=p.plan.clone().unwrap();
        p.media_appended.clear();
        assert!(crate::project::save_revision(&project,&latest,&p).is_err());
        assert_eq!(serde_json::to_value(&plan.discs[0]).unwrap(),original);assert_eq!(plan.discs.len(),2);assert_eq!(plan.discs[1].files.len(),1);
        assert!(apply(&project,&proposal).is_err());
    }
    #[test]fn cross_instance_batch_rejects_duplicate_content_and_retains_both_identities(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let mut connections=vec![];
        for instance in ["a","b"]{
            let local=root.join(instance);std::fs::create_dir(&local).unwrap();
            connections.push(ConnectionSettings{instance:instance.into(),service:Service::Sonarr,base_url:format!("https://{instance}.invalid"),
                scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:local}]});
        }
        let project=root.join("batch.json.das");let mut p=crate::project::Project::default();p.media_connections=connections.clone();
        crate::project::create_managed(&project,&p).unwrap();let(_,rev)=crate::project::load_revision(&project).unwrap();
        let mut selections=vec![];
        for (i,c) in connections.iter().enumerate(){
            let path=c.mappings[0].local_root.join("one.bin");
            std::fs::write(&path,if i==0{b"abc"}else{b"def"}).unwrap();
            let duplicate=c.mappings[0].local_root.join("two.bin");std::fs::write(&duplicate,b"abc").unwrap();
            let files=[(1,path),(2,duplicate)].into_iter().map(|(file_id,local_path)|MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id,
                remote_path:format!("/tv/{}",local_path.file_name().unwrap().to_string_lossy()),bytes:3,state:FileState::Ready,
                modified:Some(std::fs::metadata(&local_path).unwrap().modified().unwrap()),local_path:Some(local_path)}).collect();
            let attempt=inv::begin(&project,&rev,c).unwrap();inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
            let id=inv::load(&project,&rev,c).unwrap().snapshot_id.unwrap();
            for file in 1..=2{inv::review_and_store(&project,&rev,c,id,file,None).unwrap();}
            selections.push(Selection{settings:c.clone(),observation_id:id,file_id:1});
        }
        let mut duplicate=selections.clone();duplicate[1].file_id=2;
        let before=std::fs::read(&project).unwrap();assert!(propose_selections(&project,&rev,&duplicate).is_err());
        let proposal=propose_selections(&project,&rev,&selections).unwrap();
        assert_eq!(proposal.selections.len(),2);assert_eq!(std::fs::read(&project).unwrap(),before);
        apply(&project,&proposal).unwrap();let p=crate::project::load(&project).unwrap();
        assert_eq!(p.media_provenance.len(),2);assert_ne!(p.media_provenance[0].settings.instance,p.media_provenance[1].settings.instance);
    }
    #[test]fn legacy_binding_requires_unique_checksum_and_preserves_old_assignment(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let local=root.join("media");std::fs::create_dir(&local).unwrap();let path=local.join("old.bin");std::fs::write(&path,b"abc").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:local}]};
        let entry=Entry{source:path.clone(),archive:"Media/tv/1/1/old.bin".into(),bytes:3,sha256:Some(format!("{:x}",Sha256::digest(b"abc")))};
        let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];p.media_appended=vec![entry.clone()];
        p.inventory=Some(Inventory{files:vec![entry.clone()],..Default::default()});p.plan=Some(plan_mixed(&[entry],&p.capacities,p.reserve,p.strategy).unwrap());
        let old_plan=serde_json::to_value(&p.plan).unwrap();let project=root.join("legacy.json.das");let rev=crate::project::save_new_revision(&project,&p).unwrap();
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:"/tv/old.bin".into(),bytes:3,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(&path).unwrap().modified().unwrap())}]}).unwrap();
        let id=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();let selection=Selection{settings:c,observation_id:id,file_id:1};
        assert!(bind_legacy(&project,&rev,&selection).is_err());
        assert_eq!(review_version(&project,&rev,&selection,None).unwrap().state,VersionState::LegacyAssociation);
        let next=bind_legacy(&project,&rev,&selection).unwrap();let p=crate::project::load(&project).unwrap();
        assert_eq!(serde_json::to_value(&p.plan).unwrap(),old_plan);assert!(p.media_provenance[0].recovered);
        assert!(bind_legacy(&project,&next,&selection).is_err());
    }
    #[test]fn different_id_replacement_and_protected_assignments(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();let local=root.join("media");std::fs::create_dir(&local).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:local.clone()}]};
        let project=root.join("replacement.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];crate::project::create_managed(&project,&p).unwrap();
        let (_,mut rev)=crate::project::load_revision(&project).unwrap();
        let observe=|rev:&str,id:u64,name:&str,body:&[u8]|{
            let path=local.join(name);std::fs::write(&path,body).unwrap();
            let f=MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:id,remote_path:format!("/tv/{name}"),bytes:body.len() as u64,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())};
            let attempt=inv::begin(&project,rev,&c).unwrap();inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![f]}).unwrap();
            Selection{settings:c.clone(),observation_id:inv::load(&project,rev,&c).unwrap().snapshot_id.unwrap(),file_id:id}
        };
        let first=observe(&rev,1,"old.bin",b"abc");inv::review_and_store(&project,&rev,&c,first.observation_id,1,None).unwrap();
        rev=apply(&project,&propose_selections(&project,&rev,&[first]).unwrap()).unwrap();
        let p=crate::project::load(&project).unwrap();let plan=p.plan.as_ref().unwrap();let d=&plan.discs[0];
        let prior=serde_json::to_value(d).unwrap();
        let manifest=crate::image::prepare(plan,d.number).unwrap();
        let dir=crate::image::project_image_directory(&project,&p.storage).unwrap();std::fs::create_dir_all(&dir).unwrap();
        let iso=dir.join(format!("{}.iso",d.label));std::fs::write(&iso,b"synthetic occupied destination").unwrap();
        let replacement=observe(&rev,2,"renamed.bin",b"abc");
        assert_eq!(review_version(&project,&rev,&replacement,None).unwrap().state,VersionState::RelocatedContent);
        assert!(propose_version(&project,&rev,&replacement).is_err());assert_eq!(std::fs::read(&iso).unwrap(),b"synthetic occupied destination");
        std::fs::remove_file(&iso).unwrap();
        let journal=p.recording_history.as_ref().unwrap().open().unwrap();
        let job=journal.begin_bound("synthetic-recorder",&iso,&"a".repeat(64),&manifest).unwrap();
        assert!(propose_version(&project,&rev,&replacement).is_err());
        journal.finish(job,true,"synthetic write fixture; no hardware").unwrap();
        assert!(propose_version(&project,&rev,&replacement).is_err());
        journal.record_readback(job,"synthetic-recorder",true,"synthetic readback fixture").unwrap();
        assert!(propose_version(&project,&rev,&replacement).is_err());
        // Same replacement ID, new bytes at distinct path. Original recorded
        // content stays intact, and no journal record may be changed by append.
        let upgrade=observe(&rev,2,"new.bin",b"abcd");
        assert_eq!(review_version(&project,&rev,&upgrade,None).unwrap().state,VersionState::ChangedContent);
        let proposal=propose_version(&project,&rev,&upgrade).unwrap();assert!(!proposal.relocate);
        rev=apply_version(&project,&proposal).unwrap();
        let p=crate::project::load(&project).unwrap();
        assert_eq!(serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap(),prior);
        assert_eq!(p.media_provenance[1].supersedes.as_deref(),Some(p.media_provenance[0].entry.archive.as_str()));
        assert_eq!(p.recording_history.as_ref().unwrap().snapshot().unwrap().records.len(),1);
        assert_eq!(p.recording_history.as_ref().unwrap().snapshot().unwrap().records[0].job.verification_status.as_deref(),Some("content_verified"));
        let overwrite=observe(&rev,2,"new.bin",b"abcde");
        assert_eq!(review_version(&project,&rev,&overwrite,None).unwrap().state,VersionState::ChangedContent);
        let before=std::fs::read(&project).unwrap();assert!(propose_version(&project,&rev,&overwrite).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![]}).unwrap();
        let missing=Selection{settings:c.clone(),observation_id:inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap(),file_id:2};
        assert_eq!(review_version(&project,&rev,&missing,None).unwrap().state,VersionState::MissingObservation);
        assert!(propose_version(&project,&rev,&missing).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
    }
    #[test]fn relocation_and_upgrade_preserve_prior_assignments_and_reject_locked_relocation(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();let local=root.join("media");std::fs::create_dir(&local).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:local.clone()}]};
        let project=root.join("versions.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];crate::project::create_managed(&project,&p).unwrap();
        let (_,mut rev)=crate::project::load_revision(&project).unwrap();
        let observe=|rev:&str,name:&str,body:&[u8]|{
            let path=local.join(name);std::fs::write(&path,body).unwrap();
            let f=MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:format!("/tv/{name}"),bytes:body.len() as u64,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())};
            let attempt=inv::begin(&project,rev,&c).unwrap();inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![f]}).unwrap();
            let id=inv::load(&project,rev,&c).unwrap().snapshot_id.unwrap();Selection{settings:c.clone(),observation_id:id,file_id:1}
        };
        let first=observe(&rev,"old.bin",b"abc");inv::review_and_store(&project,&rev,&c,first.observation_id,1,None).unwrap();
        rev=apply(&project,&propose_selections(&project,&rev,&[first]).unwrap()).unwrap();
        let (mut p,_)=crate::project::load_revision(&project).unwrap();let original=p.media_appended[0].clone();p.plan.as_mut().unwrap().discs[0].locked=true;
        rev=crate::project::save_revision(&project,&rev,&p).unwrap();
        let second=observe(&rev,"moved.bin",b"abc");
        assert_eq!(review_version(&project,&rev,&second,None).unwrap().state,VersionState::RelocatedContent);
        assert!(propose_version(&project,&rev,&second).is_err());
        let (mut p,_)=crate::project::load_revision(&project).unwrap();p.plan.as_mut().unwrap().discs[0].locked=false;rev=crate::project::save_revision(&project,&rev,&p).unwrap();
        review_version(&project,&rev,&second,None).unwrap();let proposal=propose_version(&project,&rev,&second).unwrap();assert!(proposal.relocate);
        let before=std::fs::read(&project).unwrap();
        let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));let signal=flag.clone();
        let result=progress::scoped(move|event|{if event.stage=="Revalidating reviewed version content"{signal.store(true,std::sync::atomic::Ordering::Relaxed);}},||progress::cancellable(flag,||apply_version(&project,&proposal)));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(std::fs::read(&project).unwrap(),before);
        assert_eq!(crate::project::load_revision(&project).unwrap().1,rev);
        let source=&proposal.next.source;let stamp=refresh::file_stamp(&proposal.next).unwrap();
        let restore=|bytes:&[u8]|{std::fs::write(source,bytes).unwrap();File::options().write(true).open(source).unwrap().set_times(std::fs::FileTimes::new().set_modified(stamp)).unwrap();};
        restore(b"xyz");assert_eq!(refresh::file_stamp(&proposal.next).unwrap(),stamp);
        assert!(apply_version(&project,&proposal).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        restore(b"abc");
        rev=apply_version(&project,&proposal).unwrap();let p=crate::project::load(&project).unwrap();
        assert_eq!(p.media_appended[0],original);assert_eq!(p.media_relocations.len(),1);
        let prior=serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap();
        let third=observe(&rev,"upgrade.bin",b"abcd");assert_eq!(review_version(&project,&rev,&third,None).unwrap().state,VersionState::ChangedContent);
        let proposal=propose_version(&project,&rev,&third).unwrap();assert!(!proposal.relocate);
        rev=apply_version(&project,&proposal).unwrap();let p=crate::project::load(&project).unwrap();
        assert_eq!(p.media_appended.len(),2);assert_eq!(serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap(),prior);
        assert!(apply_version(&project,&proposal).is_err());
        assert_eq!(review_version(&project,&rev,&third,None).unwrap().state,VersionState::ExactContent);
        let cancelled=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        assert!(progress::cancellable(cancelled,||propose_selections(&project,&rev,&[third])).is_err());
    }
    #[test]fn initial_mixed_plan_includes_saved_local_inventory_and_rejects_changes(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let local=root.join("local");let media=root.join("media");
        std::fs::create_dir(&local).unwrap();std::fs::create_dir(&media).unwrap();
        std::fs::write(local.join("local.bin"),b"local").unwrap();
        let path=media.join("media.bin");std::fs::write(&path,b"media").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("mixed.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();
        let (mut p,rev)=crate::project::load_revision(&project).unwrap();
        p.sources=vec![local.clone()];
        let (rev,local_inventory)=save_initial_scan(&project,&rev,p).unwrap();
        assert_eq!(local_inventory.files.len(),1);assert!(local_inventory.files[0].sha256.is_some());
        let file=MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:"/tv/media.bin".into(),bytes:5,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(&path).unwrap().modified().unwrap())};
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![file]}).unwrap();
        let id=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();
        let proposal=propose_all_saved_scopes(&project,&rev,None).unwrap();
        assert_eq!(proposal.observation_id,id);
        assert!(proposal.initial);assert_eq!(proposal.additions.len(),1);
        assert_eq!(proposal.new_discs.iter().map(|d|d.files.len()).sum::<usize>(),2);
        let before=std::fs::read(&project).unwrap();
        std::fs::write(local.join("local.bin"),b"other").unwrap();
        assert!(apply(&project,&proposal).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        std::fs::write(local.join("local.bin"),b"local").unwrap();
        apply(&project,&proposal).unwrap();
        let p=crate::project::load(&project).unwrap();assert_eq!(p.inventory.unwrap().files.len(),2);assert_eq!(p.media_appended.len(),1);assert_eq!(p.media_provenance.len(),1);
    }
    #[test]fn indexed_batch_review_exceeds_old_limit_and_preserves_reference_evidence(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("large.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let mut files=Vec::new();
        for n in 1u64..=257{
            let name=format!("{n}.bin");let path=media.join(&name);std::fs::write(&path,n.to_le_bytes()).unwrap();
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:n,remote_path:format!("/tv/{name}"),bytes:8,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(&path).unwrap().modified().unwrap())});
        }
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let id=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();
        let ids:Vec<_>=(1..=257).collect();
        let start=std::time::Instant::now();
        let evidence=inv::review_batch_and_store(&project,&rev,&c,id,&ids,None).unwrap();
        assert_eq!(evidence.len(),257);
        for n in [1,129,257]{assert_eq!(evidence[n-1].report,media_match::inspect(&project,&rev,&c,id,n as u64,None).unwrap());}
        let proposal=propose_batch(&project,&rev,&c,id,&ids).unwrap();
        assert_eq!(proposal.additions.len(),257);
        println!("BATCH_REVIEW_MEASUREMENT candidates=257 elapsed_ms={}",start.elapsed().as_millis());
        let prior=std::fs::read(&project).unwrap();
        std::fs::write(media.join("257.bin"),999u64.to_le_bytes()).unwrap();
        assert!(apply(&project,&proposal).is_err());assert_eq!(prior,std::fs::read(&project).unwrap());
    }
    #[test]fn combined_review_reports_all_duplicate_participants_without_mutation(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("held.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let mut files=vec![];
        for id in [1,2,3]{
            let name=format!("{id}.bin");let path=media.join(&name);std::fs::write(&path,b"same").unwrap();
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:id,remote_path:format!("/tv/{name}"),bytes:4,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())});
        }
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let before=std::fs::read(&project).unwrap();
        let CombinedReview::Held(hold)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("duplicate review must hold");};
        assert_eq!(hold.revision,rev);assert_eq!(hold.rows.len(),3);
        assert!(hold.rows.iter().all(|r|r.media_duplicates==2&&r.local_duplicates==0));
        assert_eq!(hold.rows.iter().map(|r|r.selection.file_id).collect::<Vec<_>>(),vec![1,2,3]);
        assert_eq!(std::fs::read(&project).unwrap(),before);
        let mut invalid=hold.rows[0].clone();invalid.parent_id=99;
        assert!(exclude_held_file(&project,&rev,&invalid).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        let mut invalid_second=hold.rows[1].clone();invalid_second.parent_id=99;
        assert!(exclude_held_files(&project,&rev,&[hold.rows[0].clone(),invalid_second]).is_err());
        assert_eq!(std::fs::read(&project).unwrap(),before);
        assert!(exclude_held_files(&project,&rev,&[hold.rows[0].clone(),hold.rows[0].clone()]).is_err());
        let next=exclude_held_files(&project,&rev,&hold.rows[..2]).unwrap();
        let saved=crate::project::load(&project).unwrap();
        assert!(!saved.media_connections[0].allows_file(1,"/tv/1.bin").unwrap());
        assert!(!saved.media_connections[0].allows_file(1,"/tv/2.bin").unwrap());
        assert!(saved.media_connections[0].allows_file(1,"/tv/3.bin").unwrap());
        assert!(saved.media_connections[0].allows_file(2,"/tv/1.bin").unwrap());
        assert!(saved.plan.is_none());assert!(media.join("1.bin").is_file());
        assert!(inv::load(&project,&next,&saved.media_connections[0]).unwrap().stale);
        assert!(exclude_held_file(&project,&rev,&hold.rows[1]).is_err());
    }
    #[test]fn blocked_and_glob_candidates_are_actionable_without_checksum_or_plan(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("blocked.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];p.exclusions=vec!["Media/**/skip.bin".into()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let path=media.join("skip.bin");std::fs::write(&path,b"skip").unwrap();
        let files=vec![
            MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:1,remote_path:"/other/lost.bin".into(),bytes:4,local_path:None,state:FileState::Unmapped,modified:None},
            MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:2,remote_path:"/tv/skip.bin".into(),bytes:4,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(&path).unwrap().modified().unwrap())},
            MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:3,remote_path:"/tv/missing.bin".into(),bytes:4,local_path:Some(media.join("missing.bin")),state:FileState::Unavailable,modified:None},
        ];
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let before=std::fs::read(&project).unwrap();
        let CombinedReview::Held(hold)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("Blocked review must hold");};
        assert_eq!(hold.rows.len(),3);assert!(hold.rows.iter().all(|r|r.evidence.is_none()));
        assert!(hold.rows[0].scope_issue.as_ref().unwrap().contains("Unmapped"));
        assert!(hold.rows[1].scope_issue.as_ref().unwrap().contains("exclusion"));
        assert!(hold.rows[2].scope_issue.as_ref().unwrap().contains("Unavailable"));
        assert_eq!(std::fs::read(&project).unwrap(),before);
        let next=exclude_held_files(&project,&rev,&hold.rows[..1]).unwrap();
        let saved=crate::project::load(&project).unwrap();assert!(saved.plan.is_none());
        assert!(!saved.media_connections[0].allows_file(1,"/other/lost.bin").unwrap());
        assert!(saved.media_connections[0].allows_file(1,"/tv/skip.bin").unwrap());
        assert!(path.is_file());assert!(inv::load(&project,&next,&saved.media_connections[0]).unwrap().stale);
    }
    #[test]fn queue_merge_is_bounded_and_refuses_mixed_observations(){
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![]};
        let mut other=c.clone();other.instance="other".into();
        let queue=vec![Selection{settings:c.clone(),observation_id:1,file_id:1},Selection{settings:c.clone(),observation_id:1,file_id:2},Selection{settings:other.clone(),observation_id:2,file_id:1}];
        let files=std::collections::BTreeSet::from([1,3]);
        let next=merge_selection_queue(&queue,&c,1,&files).unwrap();
        assert_eq!(next.len(),4);assert_eq!(next[0],queue[1]);assert_eq!(next[1],queue[2]);
        assert_eq!(next[2].file_id,1);assert_eq!(next[3].file_id,3);
        assert!(merge_selection_queue(&queue,&c,3,&files).is_err());
        let huge=(1..=MAX_BATCH as u64).collect();
        assert!(merge_selection_queue(&queue,&c,1,&huge).is_err());
        let mut large=c.clone();large.scope=crate::media::Scope::Selected{roots:vec![],parent_ids:(1..=20_000).collect()};
        assert!(merge_selection_queue(&[],&large,1,&huge).is_err());
        assert_eq!(queue.len(),3);
    }
    #[test]fn retained_draft_budget_refuses_overflow_and_excessive_settings(){
        let mut used=0usize;
        charge_budget(&mut used,MAX_PREFLIGHT_DRAFT_BYTES,MAX_PREFLIGHT_DRAFT_BYTES).unwrap();
        assert!(charge_budget(&mut used,1,MAX_PREFLIGHT_DRAFT_BYTES).is_err());
        assert!(charge_budget(&mut used,usize::MAX,MAX_PREFLIGHT_DRAFT_BYTES).is_err());
        let mut c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![]};
        let mut rules=crate::media::HierarchyRules::new(true);
        for n in 1..=1000{rules.set_parent(n,None,false);}
        c.scope=rules.scope();
        let rows:Vec<_>=(1..=3).map(|file_id|Selection{settings:c.clone(),observation_id:1,file_id}).collect();
        let estimate=serde_json::to_vec(&c).unwrap().len()*4+2048;
        assert!(selection_budget_with_limit(&rows,estimate*2).is_err());
        assert!(selection_budget_with_limit(&rows[..2],estimate*2).is_ok());
        assert!(selection_budget(&rows).is_ok());
    }
    #[test]fn metadata_preflight_exceeds_transaction_limit_without_partial_plan(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("large-metadata.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let total=MAX_PREFLIGHT as u64;
        let stamp=std::time::SystemTime::UNIX_EPOCH+std::time::Duration::from_secs(100);
        let files:Vec<_>=(1..=total).map(|n|{let name=format!("{n}.bin");MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:n,remote_path:format!("/tv/{name}"),bytes:8,local_path:Some(media.join(name)),state:FileState::Ready,modified:Some(stamp)}}).collect();
        let before=std::fs::read(&project).unwrap();
        let publish=|files:Vec<MediaFile>|{
            let attempt=inv::begin(&project,&rev,&c).unwrap();
            inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        };
        // Separate fixtures for the clean and blocked cases avoid treating
        // a changed availability observation as a fresh baseline.
        let mut blocked=files.clone();blocked.last_mut().unwrap().state=FileState::Unavailable;blocked.last_mut().unwrap().modified=None;
        publish(blocked);
        let start=std::time::Instant::now();
        let CombinedReview::Held(hold)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("late issue must hold");};
        assert_eq!(hold.rows.len(),1);assert_eq!(hold.rows[0].selection.file_id,total);
        assert!(hold.rows[0].scope_issue.as_ref().unwrap().contains("Unavailable"));assert!(hold.rows[0].evidence.is_none());
        assert_eq!(std::fs::read(&project).unwrap(),before);
        println!("LARGE_PREFLIGHT_MEASUREMENT candidates={} elapsed_ms={}",total,start.elapsed().as_millis());
        let clean=root.join("clean-metadata.json.das");crate::project::create_managed(&clean,&p).unwrap();
        let (_,clean_rev)=crate::project::load_revision(&clean).unwrap();
        let attempt=inv::begin(&clean,&clean_rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let clean_before=std::fs::read(&clean).unwrap();
        let error=match review_all_saved_scopes(&clean,&clean_rev,None){Err(e)=>e.to_string(),Ok(_)=>panic!("oversized plan must be refused")};
        assert!(error.contains(&format!("{total} files passed metadata preflight")));
        assert_eq!(std::fs::read(&clean).unwrap(),clean_before);
    }
    #[test]fn metadata_preflight_retains_late_issue_despite_transaction_estimate(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),
            scope:crate::media::Scope::Selected{roots:vec![],parent_ids:(1..=20_000).collect()},mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("estimate.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let total=(MAX_TRANSACTION_DRAFT_BYTES/settings_estimate(&c).unwrap()+1) as u64;
        assert!(total<MAX_BATCH as u64);
        let stamp=std::time::SystemTime::UNIX_EPOCH+std::time::Duration::from_secs(100);
        let files:Vec<_>=(1..=total).map(|n|{let name=format!("{n}.bin");MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:n,remote_path:format!("/tv/{name}"),bytes:8,local_path:Some(media.join(name)),state:if n==total{FileState::Unavailable}else{FileState::Ready},modified:if n==total{None}else{Some(stamp)}}}).collect();
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let before=std::fs::read(&project).unwrap();
        let CombinedReview::Held(hold)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("late metadata issue must remain actionable");};
        assert_eq!(hold.rows.len(),1);assert_eq!(hold.rows[0].selection.file_id,total);
        assert!(hold.rows[0].evidence.is_none());assert_eq!(std::fs::read(&project).unwrap(),before);
    }
    // Windows process counters are lifetime high-water marks, not allocator
    // estimates. Isolate the existing synthetic test from the other parallel
    // tests in a child of the same harness; run the workload only once.
    #[cfg(windows)]
    fn batch_memory_sample(stage:&str){
        #[repr(C)]
        struct Counters{
            cb:u32,page_fault_count:u32,peak_working_set:usize,working_set:usize,
            quota_peak_paged_pool:usize,quota_paged_pool:usize,
            quota_peak_nonpaged_pool:usize,quota_nonpaged_pool:usize,
            pagefile:usize,peak_pagefile:usize,
        }
        #[link(name="kernel32")]
        extern "system"{fn GetCurrentProcess()->*mut std::ffi::c_void;}
        #[link(name="psapi")]
        extern "system"{fn GetProcessMemoryInfo(process:*mut std::ffi::c_void,counters:*mut Counters,size:u32)->i32;}
        let mut counters=Counters{cb:std::mem::size_of::<Counters>() as u32,page_fault_count:0,
            peak_working_set:0,working_set:0,quota_peak_paged_pool:0,quota_paged_pool:0,
            quota_peak_nonpaged_pool:0,quota_nonpaged_pool:0,pagefile:0,peak_pagefile:0};
        let size=counters.cb;
        // The current-process pseudo-handle requires no CloseHandle.
        let ok=unsafe{GetProcessMemoryInfo(GetCurrentProcess(),&mut counters,size)};
        assert_ne!(ok,0,"Process memory query failed: {}",std::io::Error::last_os_error());
        assert!(counters.working_set>0&&counters.peak_working_set>=counters.working_set);
        println!("FULL_BATCH_MEMORY stage={stage} working_set_bytes={} lifetime_peak_working_set_bytes={} pagefile_bytes={} lifetime_peak_pagefile_bytes={}",
            counters.working_set,counters.peak_working_set,counters.pagefile,counters.peak_pagefile);
    }
    #[cfg(not(windows))]
    fn batch_memory_sample(_stage:&str){}
    #[test]fn full_batch_capacity_measurement(){
        #[cfg(windows)]
        {
            const CHILD:&str="DAS_TEST_FULL_BATCH_MEMORY_CHILD";
            if std::env::var_os(CHILD).is_none(){
                let output=std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact","media_append::tests::full_batch_capacity_measurement","--nocapture","--test-threads=1"])
                    .env(CHILD,"1").output().unwrap();
                let stdout=String::from_utf8_lossy(&output.stdout);
                println!("{stdout}");
                eprintln!("{}",String::from_utf8_lossy(&output.stderr));
                assert!(output.status.success(),"Isolated full-batch test failed");
                assert!(stdout.contains("FULL_BATCH_MEMORY stage=after_apply_validation")&&stdout.contains("test result: ok. 1 passed"),
                    "Isolated harness did not execute the expected test");
                return;
            }
        }
        batch_memory_sample("before_fixture");
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("full.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let mut files=Vec::new();
        for n in 1..=MAX_BATCH as u64{
            let name=format!("{n}.bin");let path=media.join(&name);std::fs::write(&path,n.to_le_bytes()).unwrap();
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:n,remote_path:format!("/tv/{name}"),bytes:8,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())});
        }
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let before=std::fs::read(&project).unwrap();
        batch_memory_sample("before_proposal");
        let start=std::time::Instant::now();
        let CombinedReview::Ready(proposal)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("distinct full batch held");};
        batch_memory_sample("after_proposal");
        assert_eq!(proposal.additions.len(),MAX_BATCH);
        println!("FULL_BATCH_MEASUREMENT candidates={} elapsed_ms={}",MAX_BATCH,start.elapsed().as_millis());
        assert_eq!(std::fs::read(&project).unwrap(),before);
        let old_observation=inv::load(&project,&rev,&c).unwrap().snapshot_id.unwrap();
        assert!(proposal.selections.iter().all(|v|v.observation_id==old_observation));
        let mut invalid=proposal.clone();
        invalid.selections.push(invalid.selections[0].clone());
        assert!(apply(&project,&invalid).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        drop(invalid);
        // Preserve exact expected provenance for the post-apply assertion
        // without retaining a duplicate vector or the approved proposal
        // through apply. This file belongs only to the synthetic fixture.
        let expected_path=root.join("expected-provenance.json");
        {
            let mut writer=std::io::BufWriter::new(std::fs::File::create(&expected_path).unwrap());
            serde_json::to_writer(&mut writer,&proposal.provenance).unwrap();
            std::io::Write::flush(&mut writer).unwrap();
        }
        println!("FULL_BATCH_APPLY_MODE owned");
        batch_memory_sample("before_apply");
        let start=std::time::Instant::now();let next=apply_owned(&project,proposal).unwrap();
        let apply_elapsed=start.elapsed();
        batch_memory_sample("after_apply");
        println!("FULL_BATCH_COMMIT_MEASUREMENT candidates={} elapsed_ms={}",MAX_BATCH,apply_elapsed.as_millis());
        let saved=crate::project::load(&project).unwrap();
        let expected:Vec<Provenance>=serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(expected_path).unwrap())).unwrap();
        assert_eq!(saved.media_appended.len(),MAX_BATCH);assert_eq!(saved.media_provenance,expected);
        drop(expected);
        assert_eq!(saved.inventory.as_ref().unwrap().files.len(),MAX_BATCH);
        assert_eq!(saved.plan.as_ref().unwrap().discs.iter().map(|d|d.files.len()).sum::<usize>(),MAX_BATCH);
        assert!(saved.recording_history.as_ref().unwrap().snapshot().unwrap().records.is_empty());
        assert_eq!(crate::project::load_revision(&project).unwrap().1,next);
        println!("FULL_BATCH_APPLY_MEASUREMENT candidates={} elapsed_ms={}",MAX_BATCH,start.elapsed().as_millis());
        batch_memory_sample("after_apply_validation");
    }
    #[test]fn duplicate_across_old_batch_boundary_holds_both(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("boundary.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();let (_,rev)=crate::project::load_revision(&project).unwrap();
        let mut files=Vec::new();
        for n in 1..=32769u64{
            let name=format!("{n}.bin");let path=media.join(&name);
            let content=if n==32769{1}else{n};std::fs::write(&path,content.to_le_bytes()).unwrap();
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:n,remote_path:format!("/tv/{name}"),bytes:8,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())});
        }
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let before=std::fs::read(&project).unwrap();
        let CombinedReview::Held(hold)=review_all_saved_scopes(&project,&rev,None).unwrap() else{panic!("cross-boundary duplicate must hold");};
        assert_eq!(hold.rows.iter().map(|r|r.selection.file_id).collect::<Vec<_>>(),vec![1,32769]);
        assert!(hold.rows.iter().all(|r|r.media_duplicates==1));
        assert_eq!(std::fs::read(&project).unwrap(),before);
    }
    #[test]fn initial_media_batch_and_duplicate_hold_are_atomic(){
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let media=root.join("media");std::fs::create_dir(&media).unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:media.clone()}]};
        let project=root.join("initial.json.das");let mut p=crate::project::Project::default();p.media_connections=vec![c.clone()];
        crate::project::create_managed(&project,&p).unwrap();
        let (_,rev)=crate::project::load_revision(&project).unwrap();
        let mut files=vec![];
        for (id,body) in [(1,b"abc"),(2,b"def"),(3,b"abc")]{
            let name=format!("{id}.bin");let path=media.join(&name);std::fs::write(&path,body).unwrap();
            files.push(MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:id,remote_path:format!("/tv/{name}"),
                bytes:3,local_path:Some(path.clone()),state:FileState::Ready,modified:Some(std::fs::metadata(path).unwrap().modified().unwrap())});
        }
        let attempt=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let first=inv::load(&project,&rev,&c).unwrap();
        let again=inv::begin(&project,&rev,&c).unwrap();
        inv::finish(&again,first.snapshot.unwrap().review).unwrap();
        let view=inv::load(&project,&rev,&c).unwrap();assert_eq!(view.baseline_ids.len(),3);
        let id=view.snapshot_id.unwrap();
        for file in 1..=3{inv::review_and_store(&project,&rev,&c,id,file,None).unwrap();}
        let before=std::fs::read(&project).unwrap();
        assert!(propose_batch(&project,&rev,&c,id,&[1,3]).is_err());assert_eq!(std::fs::read(&project).unwrap(),before);
        let proposal=propose_batch(&project,&rev,&c,id,&[2,1]).unwrap();assert!(proposal.initial);
        assert_eq!(proposal.file_ids,vec![1,2]);apply(&project,&proposal).unwrap();
        let (p,next_rev)=crate::project::load_revision(&project).unwrap();assert_eq!(p.media_appended.len(),2);assert_eq!(p.media_provenance.len(),2);
        let selection=Selection{settings:c.clone(),observation_id:id,file_id:1};
        assert_eq!(review_version(&project,&next_rev,&selection,None).unwrap().state,VersionState::ExactContent);
        let saved=p.inventory.unwrap();
        assert_eq!(reconstruct(&saved,Inventory::default(),&p.media_appended).unwrap().files,saved.files);
        assert!(reconstruct(&saved,saved.clone(),&p.media_appended).is_err());
        let empty=Inventory::default();assert!(preserve_planned_inventory(&saved,empty).is_err());
    }
}
