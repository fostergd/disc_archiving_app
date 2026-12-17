//! Read-only refresh review against authoritative saved inventory, plan and journal.
//! Review and explicitly approved append-only plan updates. Never writes media.
use super::*;
use crate::project::Project;

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum Kind{New,Known,Recorded,Changed,Conflict,Missing,Duplicate,HistoryBlocked,Declared}
impl Kind{
    pub fn label(self)->&'static str{match self{
        Self::New=>"Candidate new file",Self::Known=>"Known path and size",Self::Recorded=>"Recorded path and size",
        Self::Changed=>"Content or size changed",Self::Conflict=>"Path conflict / review",Self::Missing=>"Not found in completed refresh",
        Self::Duplicate=>"Matching known content / review",Self::HistoryBlocked=>"Unresolved recording evidence",Self::Declared=>"Marked archived externally (owner declaration)"
    }}
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Row{pub kind:Kind,pub entry:Entry}
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Report{pub rows:Vec<Row>,pub warnings:Vec<String>,pub history_complete:bool}
impl Report{pub fn count(&self,kind:Kind)->usize{self.rows.iter().filter(|r|r.kind==kind).count()}}
fn key(path:&Path)->String{
    let s=path.to_string_lossy();
    #[cfg(windows)]{s.to_lowercase()}
    #[cfg(not(windows))]{s.into_owned()}
}
/// Explicit subtree override, relative to an original selected source.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct SubtreePolicy{pub source:PathBuf,pub relative:PathBuf,pub refresh:bool}
pub fn validate_policies(sources:&[PathBuf],rules:&[SubtreePolicy])->Result<()>{
    let mut seen=HashSet::new();
    if rules.len()>20_000{bail!("Too many subtree refresh policies");}
    for rule in rules{
        if !sources.contains(&rule.source)||rule.relative.as_os_str().is_empty()||
            !rule.relative.components().all(|c|matches!(c,std::path::Component::Normal(_)))||
            !seen.insert((key(&rule.source),key(&rule.relative))){bail!("Invalid or duplicate subtree refresh policy");}
    }
    Ok(())
}
/// Independent archive inclusion rules, relative to selected source roots.
/// A selected root includes unseen descendants; the nearest rule wins.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct SourceSelectionRule{pub source:PathBuf,pub relative:PathBuf,pub include:bool}
pub fn validate_selection(sources:&[PathBuf],rules:&[SourceSelectionRule])->Result<()>{
    if rules.len()>20_000{bail!("Too many source selection rules");}
    let mut seen=HashSet::new();
    for rule in rules{
        if !sources.contains(&rule.source)||rule.relative.as_os_str().is_empty()||
            !rule.relative.components().all(|c|matches!(c,std::path::Component::Normal(_)))||
            !seen.insert((key(&rule.source),key(&rule.relative))){bail!("Invalid or duplicate source selection rule");}
    }
    Ok(())
}
pub fn source_selected(source:&Path,relative:&Path,rules:&[SourceSelectionRule])->bool{
    let relative=PathBuf::from(key(relative));
    rules.iter().filter(|r|r.source==source&&relative.starts_with(PathBuf::from(key(&r.relative))))
        .max_by_key(|r|r.relative.components().count()).map(|r|r.include).unwrap_or(true)
}
pub fn source_partial(source:&Path,relative:&Path,rules:&[SourceSelectionRule])->bool{
    let selected=source_selected(source,relative,rules);
    let rel=PathBuf::from(key(relative));
    rules.iter().any(|r|r.source==source&&r.include!=selected&&PathBuf::from(key(&r.relative)).starts_with(&rel))
}
pub fn set_source_selection(rules:&mut Vec<SourceSelectionRule>,source:&Path,relative:&Path,include:bool){
    let relative_key=PathBuf::from(key(relative));
    rules.retain(|r|r.source!=source||!PathBuf::from(key(&r.relative)).starts_with(&relative_key));
    if !relative.as_os_str().is_empty()&&source_selected(source,relative,rules)!=include{
        rules.push(SourceSelectionRule{source:source.to_owned(),relative:relative.to_owned(),include});
    }
}
struct SelectionIndex{rules:HashMap<PathBuf,bool>,spines:HashSet<PathBuf>}
impl SelectionIndex{
    fn new(source:&Path,rules:&[SourceSelectionRule])->Self{
        let mut index=Self{rules:HashMap::new(),spines:HashSet::new()};
        for r in rules.iter().filter(|r|r.source==source){
            let rel=PathBuf::from(key(&r.relative));
            if r.include{index.spines.extend(rel.ancestors().map(Path::to_owned));}
            index.rules.insert(rel,r.include);
        }
        index
    }
    fn includes(&self,rel:&Path)->bool{
        PathBuf::from(key(rel)).ancestors().find_map(|p|self.rules.get(p).copied()).unwrap_or(true)
    }
    fn visit(&self,rel:&Path,dir:bool)->bool{self.includes(rel)||(dir&&self.spines.contains(&PathBuf::from(key(rel))))}
}
/// Retain the original scanner's root naming and glob behavior. When rules
/// exist, reject ambiguous overlapping canonical roots instead of guessing.
pub fn scan_selected(sources:&[PathBuf],options:&ScanOptions,rules:&[SourceSelectionRule])->Result<Inventory>{
    progress::checkpoint()?;
    validate_selection(sources,rules)?;
    if rules.is_empty(){return scan(sources,options);}
    let mut roots:Vec<(PathBuf,SelectionIndex)>=Vec::new();
    for source in sources{
        let meta=progress::io_boundary(||std::fs::symlink_metadata(source))??;
        if redirected(&meta){bail!("Redirected selected source");}
        let root=progress::io_boundary(||source.canonicalize())??;
        if roots.iter().any(|(other,_)|overlaps(&root,other)){bail!("Overlapping source roots require explicit reconciliation before using subtree selections");}
        roots.push((root,SelectionIndex::new(source,rules)));
    }
    let canonical:Vec<_>=roots.iter().map(|(root,_)|root.clone()).collect();
    let inventory=scan_filtered(&canonical,options,|path,dir|{
        roots.iter().any(|(root,index)|path.strip_prefix(root).ok().is_some_and(|rel|index.visit(rel,dir)))
    })?;
    for (source,(root,_)) in sources.iter().zip(&roots){
        if redirected(&progress::io_boundary(||std::fs::symlink_metadata(source))??)||progress::io_boundary(||source.canonicalize())??!=*root{bail!("Source identity changed during scan");}
    }
    progress::checkpoint()?;
    Ok(inventory)
}
/// Explicit folder-policy discovery only, not a refresh or inventory observation.
pub fn browse_subfolders(source:&Path)->Result<Vec<PathBuf>>{
    let metadata=progress::io_boundary(||std::fs::symlink_metadata(source))??;
    if redirected(&metadata)||!metadata.is_dir(){bail!("Select a regular directory source");}
    let root=progress::io_boundary(||source.canonicalize())??;
    let mut rows=Vec::new();
    let mut walk=WalkDir::new(&root).follow_links(false).sort_by_file_name().into_iter();
    while let Some(item)=progress::native_read_boundary(||walk.next())?{
        let item=item?;
        if !item.file_type().is_dir(){continue;}
        let metadata=progress::io_boundary(||std::fs::symlink_metadata(item.path()))??;
        if redirected(&metadata){walk.skip_current_dir();continue;}
        if item.depth()==0{continue;}
        if rows.len()>=100_000{bail!("Folder browser exceeds 100000 directories; select a smaller source");}
        rows.push(item.path().strip_prefix(&root)?.to_owned());
        progress::report("Browsing source directories",rows.len() as u64,None,progress::Unit::Files);
    }
    if progress::io_boundary(||source.canonicalize())??!=root||redirected(&progress::io_boundary(||std::fs::symlink_metadata(source))??){bail!("Source identity changed during browsing");}
    progress::checkpoint()?;
    Ok(rows)
}
pub fn folder_refresh_state(source:&Path,relative:&Path,default:bool,rules:&[SubtreePolicy])->bool{
    let relative=PathBuf::from(key(relative));
    rules.iter().filter(|r|r.source==source&&relative.starts_with(PathBuf::from(key(&r.relative))))
        .max_by_key(|r|r.relative.components().count()).map(|r|r.refresh).unwrap_or(default)
}
struct PolicyIndex{default:bool,rules:HashMap<PathBuf,bool>,spines:HashSet<PathBuf>}
impl PolicyIndex{
    fn new(p:&Project,source:&Path)->Self{
        let mut rules=HashMap::new();let mut spines=HashSet::new();
        for rule in p.subtree_refresh.iter().filter(|r|r.source.as_path()==source){
            let relative=PathBuf::from(key(&rule.relative));
            if rule.refresh{for a in relative.ancestors(){spines.insert(a.to_owned());}}
            rules.insert(relative,rule.refresh);
        }
        Self{default:p.refreshable_sources.iter().any(|r|r==source),rules,spines}
    }
    fn enabled(&self,relative:&Path)->bool{
        let relative=PathBuf::from(key(relative));
        relative.ancestors().find_map(|a|self.rules.get(a).copied()).unwrap_or(self.default)
    }
    fn visit(&self,relative:&Path,directory:bool)->bool{
        self.enabled(relative)||(directory&&self.spines.contains(&PathBuf::from(key(relative))))
    }
}
#[derive(Clone,Debug,Default,PartialEq,Eq)]
pub struct SourceTotal{pub files:usize,pub bytes:u64}
impl SourceTotal{fn add(&mut self,e:&Entry){self.files+=1;self.bytes=self.bytes.saturating_add(e.bytes);}}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct PhysicalSourceSummary{
    pub rows:Vec<(PathBuf,bool,SourceTotal)>,
    pub ambiguous:SourceTotal,pub unmatched:SourceTotal,pub media:SourceTotal,
}
/// Explicit metadata-only root resolution. Attribute saved canonical entry
/// paths, never guess when multiple roots or unavailable roots could match.
pub fn physical_source_summary(project:&Path,revision:&str)->Result<PhysicalSourceSummary>{
    progress::checkpoint()?;
    let (p,actual)=crate::project::load_revision(project)?;
    if actual!=revision{bail!("Saved project changed");}
    let inventory=p.inventory.as_ref().context("No saved inventory")?;
    let roots:Vec<_>=p.sources.iter().map(|path|resolve_attribution_root(path)).collect::<Result<_>>()?;
    let incomplete=roots.iter().any(Option::is_none);
    let active=crate::media_append::active_entries(&p.media_appended,&p.media_relocations)?;
    let media:HashMap<_,_>=active.iter().map(|e|(&e.archive,e)).collect();
    let mut summary=PhysicalSourceSummary{rows:p.sources.iter().zip(&roots).map(|(p,r)|(p.clone(),r.is_some(),SourceTotal::default())).collect(),ambiguous:Default::default(),unmatched:Default::default(),media:Default::default()};
    for e in &inventory.files{
        progress::checkpoint()?;
        if media.get(&e.archive).is_some_and(|v|*v==e){summary.media.add(e);continue;}
        let path=PathBuf::from(key(&e.source));
        let matches:Vec<_>=roots.iter().enumerate().filter_map(|(i,r)|r.as_ref().filter(|r|path.starts_with(PathBuf::from(key(r)))).map(|_|i)).collect();
        match matches.as_slice(){
            [i] if !incomplete=>summary.rows[*i].2.add(e),
            [] if !incomplete=>summary.unmatched.add(e),
            _=>summary.ambiguous.add(e),
        }
    }
    for (path,root) in p.sources.iter().zip(&roots){
        progress::checkpoint()?;
        if resolve_attribution_root(path)?!=*root{bail!("Source root identity changed during attribution");}
    }
    if crate::project::saved_revision_token(project)?!=revision{bail!("Saved project changed during attribution");}
    progress::checkpoint()?;
    Ok(summary)
}
fn resolve_attribution_root(path:&Path)->Result<Option<PathBuf>>{
    let metadata=progress::io_boundary(||std::fs::symlink_metadata(path))?;
    match metadata{
        Ok(m) if !redirected(&m)=>Ok(progress::io_boundary(||path.canonicalize())?.ok()),
        _=>Ok(None),
    }
}
fn overlaps(a:&Path,b:&Path)->bool{
    let a=PathBuf::from(key(a));let b=PathBuf::from(key(b));
    a.starts_with(&b)||b.starts_with(&a)
}
// Classification only needs normalized identities, size consistency and
// whether any matching evidence was recorded. Do not duplicate entire
// inventory/plan entries (including paths and hashes) in the refresh index.
struct IndexedSource{archive:String,bytes:u64,archive_conflict:bool,size_conflict:bool,recorded:bool}
struct IndexedArchive{source:String,conflict:bool}
#[derive(Default)]
struct Index{by_source:HashMap<String,IndexedSource>,by_archive:HashMap<String,IndexedArchive>}
impl Index{
    fn add(&mut self,e:&Entry,recorded:bool){
        let source=key(&e.source);let archive=e.archive.to_lowercase();
        // Repeated inventory/plan evidence only updates flags. Do not allocate
        // owned duplicate map keys or summary strings for occupied entries.
        if let Some(old)=self.by_archive.get_mut(&archive){old.conflict|=old.source!=source;}
        else{self.by_archive.insert(archive.clone(),IndexedArchive{source:source.clone(),conflict:false});}
        if let Some(old)=self.by_source.get_mut(&source){
            old.archive_conflict|=old.archive!=archive;
            old.size_conflict|=old.bytes!=e.bytes;
            old.recorded|=recorded;
        }else{self.by_source.insert(source,IndexedSource{archive,bytes:e.bytes,archive_conflict:false,size_conflict:false,recorded});}
    }
    fn classify(&self,e:&Entry)->Kind{
        let source=key(&e.source);let archive=e.archive.to_lowercase();
        if self.by_archive.get(&archive).is_some_and(|old|old.conflict||old.source!=source){return Kind::Conflict;}
        match self.by_source.get(&source){
            None=>Kind::New,
            Some(old)=>{
                if old.archive_conflict||old.archive!=archive{return Kind::Conflict;}
                if old.size_conflict||old.bytes!=e.bytes{return Kind::Changed;}
                if old.recorded{Kind::Recorded}else{Kind::Known}
            }
        }
    }
}
pub fn inspect_saved(path:&Path,expected:&str)->Result<Report>{
    progress::checkpoint()?;
    let (p,rev)=crate::project::load_revision(path)?;
    if rev!=expected{bail!("Saved project changed; reopen before refreshing");}
    inspect_revision_snapshot(path,expected,&p)
}
// The caller has already loaded and verified this exact saved revision.
// Reuse the immutable snapshot, but independently recheck the live revision
// after filesystem inspection, before trusting its results.
fn inspect_revision_snapshot(path:&Path,expected:&str,p:&Project)->Result<Report>{
    progress::checkpoint()?;
    let report=inspect(p)?;
    if crate::project::saved_revision_token(path)?!=expected{bail!("Saved project changed during refresh; repeat after reopening");}
    progress::checkpoint()?;
    Ok(report)
}
// Preserve cancellation as an error, while ordinary unavailable metadata
// remains a conservative refresh hold rather than a missing-file result.
// A missing output directory is allowed; an inaccessible or redirected
// directory is not evidence that a new image destination is safe.
fn validate_append_image_directory(path:&Path)->Result<()>{
    match progress::io_boundary(||std::fs::symlink_metadata(path))?{
        Ok(meta) if meta.is_dir()&&!redirected(&meta)=>Ok(()),
        Ok(_)=>bail!("Project image directory is redirected or invalid"),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(()),
        Err(e)=>Err(e.into()),
    }
}
fn refresh_directory_available(path:&Path)->Result<bool>{
    Ok(progress::io_boundary(||std::fs::symlink_metadata(path))?.ok().is_some_and(|m|m.is_dir()&&!redirected(&m)))
}
fn refresh_root_matches(source:&Path,root:&Path)->Result<bool>{
    Ok(progress::io_boundary(||std::fs::symlink_metadata(source))?.ok().is_some_and(|m|!redirected(&m))
        &&progress::io_boundary(||source.canonicalize())?.ok().as_deref()==Some(root))
}
pub fn inspect(p:&Project)->Result<Report>{
    progress::checkpoint()?;
    p.validate()?;
    let inventory=p.inventory.as_ref().context("Scan the initial inventory before refreshing")?;
    if !inventory.errors.is_empty(){bail!("Resolve initial scan errors before refreshing");}
    let mut report=Report{rows:vec![],warnings:vec![],history_complete:false};
    progress::checkpoint()?;
    let mut index=Index::default();
    for f in &inventory.files{progress::checkpoint()?;index.add(f,false);}
    if let Some(plan)=&p.plan{for f in plan.discs.iter().flat_map(|d|&d.files).chain(&plan.oversized){progress::checkpoint()?;index.add(f,false);}}
    let mut uncertain=Index::default();
    match p.recording_history.as_ref().map(|l|l.snapshot()){
        Some(Ok(snapshot))=>{
            report.history_complete=true;
            for r in snapshot.records{
                progress::checkpoint()?;
                if r.job.state!="written_unverified"&&r.job.reconciliation.is_some(){continue;}
                if let Some(m)=r.manifest{
                    for f in m.files{
                        progress::checkpoint()?;
                        let e=Entry{source:f.source,archive:f.archive,bytes:f.bytes,sha256:Some(f.sha256)};
                        if r.job.state=="written_unverified"{index.add(&e,true);}else{uncertain.add(&e,false);}
                    }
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
        progress::checkpoint()?;
        let resolved=(||->Result<PathBuf>{
            let m=progress::io_boundary(||std::fs::symlink_metadata(source))??;
            if redirected(&m){bail!("Redirected source");}
            Ok(progress::io_boundary(||source.canonicalize())??)
        })();
        progress::checkpoint()?;
        match resolved{
            Ok(root)=>roots.push((source,root)),
            Err(e)=>{unresolved=true;report.warnings.push(format!("Source identity unavailable: {}: {e:#}",source.display()));}
        }
    }
    progress::checkpoint()?;
    if unresolved{
        report.warnings.push("Refresh paused: overlapping sources cannot be ruled out while a configured root is unavailable. Saved inventory retained.".into());
        return Ok(report);
    }
    let options=ScanOptions{extensions:p.extensions.clone(),exclude:p.exclusions.clone(),hash:false};
    let mut candidates=Vec::new();
    let mut completed=Vec::new();
    for (i,(source,root)) in roots.iter().enumerate(){
        progress::checkpoint()?;
        let policy=PolicyIndex::new(p,source);
        let selection=SelectionIndex::new(source,&p.source_selection);
        if !policy.visit(Path::new(""),true){continue;}
        if roots.iter().enumerate().any(|(j,(_,other))|j!=i&&overlaps(root,other)){
            report.warnings.push(format!("Overlapping source skipped: {}",source.display()));continue;
        }
        // A configured active subtree must remain a regular directory. Do not
        // turn an unavailable subtree into a completed missing-file observation.
        let mut unavailable=false;
        for rule in p.subtree_refresh.iter().filter(|r|r.source.as_path()==source.as_path()&&r.refresh){
            let mut path=root.clone();
            for part in rule.relative.components(){
                progress::checkpoint()?;
                path.push(part.as_os_str());
                if !refresh_directory_available(&path)?{
                    unavailable=true;break;
                }
            }
        }
        progress::checkpoint()?;
        if unavailable{report.warnings.push(format!("Selected refresh subtree unavailable: {}",source.display()));continue;}
        let scanned=scan_filtered(std::slice::from_ref(root),&options,|path,directory|{
            path.strip_prefix(root).ok().is_some_and(|rel|policy.visit(rel,directory)&&selection.visit(rel,directory))
        });
        // A cancelled scan is not an ordinary unavailable-source report.
        progress::checkpoint()?;
        match scanned{
            Ok(current) if current.errors.is_empty()=>{
                // scan can exclude redirected roots rather than error; verify root
                // identity again before interpreting absence as a missing file.
                let same=refresh_root_matches(source,root)?;
                if !same{report.warnings.push(format!("Source changed during refresh: {}",source.display()));continue;}
                completed.push((root.clone(),policy,selection));candidates.extend(current.files);
            }
            Ok(current)=>report.warnings.push(format!("Incomplete refresh of {}: {} scan errors; inventory retained",source.display(),current.errors.len())),
            Err(e)=>report.warnings.push(format!("Refresh unavailable for {}: {e:#}",source.display())),
        }
    }
    let mut fresh=Index::default();
    let mut seen=HashSet::new();
    for f in &candidates{progress::checkpoint()?;fresh.add(f,false);seen.insert(key(&f.source));}
    for f in candidates{
        progress::checkpoint()?;
        let kind=if fresh.classify(&f)==Kind::Conflict{Kind::Conflict}
            else if uncertain.classify(&f)!=Kind::New{Kind::HistoryBlocked}
            else {
                let known=index.classify(&f);
                if matches!(known,Kind::New|Kind::Known){
                    match crate::manual_archive::current_match(&p.manual_archive,&f){
                        Ok(Some(true))=>Kind::Declared,
                        Ok(Some(false))=>Kind::Changed,
                        Ok(None)=>known,
                        Err(_)=>Kind::Conflict,
                    }
                }else{known}
            };
        report.rows.push(Row{kind,entry:f});
    }
    for f in &inventory.files{
        progress::checkpoint()?;
        if completed.iter().any(|(r,policy,selection)|PathBuf::from(key(&f.source)).strip_prefix(PathBuf::from(key(r))).ok().is_some_and(|rel|policy.enabled(rel)&&selection.includes(rel)))&&!seen.contains(&key(&f.source)){
            report.rows.push(Row{kind:Kind::Missing,entry:f.clone()});
        }
    }
    report.rows.sort_by(|a,b|natural_cmp(&a.entry.archive,&b.entry.archive));
    progress::checkpoint()?;
    Ok(report)
}

/// Review exact candidates and a plan delta before allowing an append.
/// Existing discs (including pending ones) are immutable in this increment:
/// unregistered legacy/prepared images and external writers may exist.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Addition{
    pub entry:Entry,
    pub modified:std::time::SystemTime,
}
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Proposal{
    pub revision:String,
    pub additions:Vec<Addition>,
    pub held_duplicates:Vec<Entry>,
    pub new_discs:Vec<Disc>,
    pub unassigned:Vec<Entry>,
}
fn clean_candidates(report:&Report)->Result<impl Iterator<Item=&Entry>>{
    if !report.history_complete||!report.warnings.is_empty(){bail!("Resolve refresh or history warnings before updating the plan");}
    Ok(report.rows.iter().filter(|r|r.kind==Kind::New).map(|r|&r.entry))
}
fn reviewed_candidate_metadata_matches<'a,'b>(reviewed:impl Iterator<Item=&'a Entry>,current:impl Iterator<Item=&'b Entry>)->bool{
    // Live inspection produces metadata-only entries. Retain exact path,
    // archive and size comparison; reviewed checksums are checked separately.
    let mut reviewed=reviewed;let mut current=current;
    loop{match (reviewed.next(),current.next()){
        (None,None)=>return true,
        (Some(a),Some(b)) if a.source==b.source&&a.archive==b.archive&&a.bytes==b.bytes&&b.sha256.is_none()=>{},
        _=>return false,
    }}
}
pub(crate) fn file_stamp(e:&Entry)->Result<std::time::SystemTime>{
    let m=progress::io_boundary(||std::fs::symlink_metadata(&e.source))??;
    if redirected(&m)||!m.is_file()||m.len()!=e.bytes||progress::io_boundary(||e.source.canonicalize())??!=e.source{
        bail!("Candidate identity changed: {}",e.archive);
    }
    Ok(m.modified()?)
}
fn hash_candidate(e:&Entry)->Result<String>{
    let before=file_stamp(e)?;
    hash_candidate_at_stamp(e,before)
}
// Reuse the caller's immediately preceding identity/stamp check, rather
// than opening and canonicalizing the same path twice before hashing.
fn hash_candidate_at_stamp(e:&Entry,before:std::time::SystemTime)->Result<String>{
    let h=digest_stage(&e.source,"Checking candidate file content",e.bytes)?;
    if file_stamp(e)?!=before{bail!("Candidate changed during checksum: {}",e.archive);}
    Ok(h)
}
pub(crate) fn bound_history(p:&Project)->Result<crate::jobs::Snapshot>{
    let snapshot=p.recording_history.as_ref().context("Link the original recording journal before adding files")?.snapshot()?;
    for r in &snapshot.records{
        if r.job.state!="written_unverified"&&r.job.reconciliation.is_none(){bail!("Unresolved recording attempt; inspect journal before updating plan");}
        if r.manifest.is_none()&&r.job.reconciliation.is_none(){bail!("Recording manifest missing; inspect journal");}
    }
    Ok(snapshot)
}
pub(crate) fn known_hashes(p:&Project,history:&crate::jobs::Snapshot)->HashMap<u64,HashSet<String>>{
    let mut result:HashMap<u64,HashSet<String>>=HashMap::new();
    for e in p.inventory.iter().flat_map(|i|&i.files){
        if let Some(h)=&e.sha256{result.entry(e.bytes).or_default().insert(h.to_ascii_lowercase());}
    }
    for mark in &p.manual_archive{
        if let Some(h)=&mark.entry.sha256{result.entry(mark.entry.bytes).or_default().insert(h.to_ascii_lowercase());}
    }
    for f in history.records.iter().filter(|r|r.job.state=="written_unverified").filter_map(|r|r.manifest.as_ref()).flat_map(|m|&m.files){
        result.entry(f.bytes).or_default().insert(f.sha256.to_ascii_lowercase());
    }
    result
}
fn occupied(path:&Path)->Result<bool>{
    match progress::io_boundary(||std::fs::symlink_metadata(path))?{Ok(_)=>Ok(true),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),Err(e)=>Err(e.into())}
}
pub(crate) fn append_plan(path:&Path,p:&Project,history:&crate::jobs::Snapshot,additions:&[Addition])->Result<(Vec<Disc>,Vec<Entry>)>{
    let prior=p.plan.as_ref().context("Create an initial disc plan before adding files")?;
    let mut number=prior.discs.iter().map(|d|d.number).max().unwrap_or(0);
    let mut labels:HashSet<String>=prior.discs.iter().map(|d|d.label.to_ascii_lowercase()).collect();
    // Reserve identities even for reconciled historical attempts.
    for r in &history.records{
        number=number.max(usize::try_from(r.job.disc_number).context("Invalid historic disc number")?);
        labels.insert(r.job.label.to_ascii_lowercase());
    }
    // Reserve identities and content from all registered prepared images.
    // Unknown/missing metadata prevents a safe update, rather than guessing.
    let mut prepared_sources=HashSet::new();let mut prepared_names=HashSet::new();let mut prepared_hashes=HashSet::new();
    for image in &p.prepared_images{
        let (receipt,manifest)=crate::image::load_managed_image(image)?.context("Prepared image metadata unavailable; recover it before updating plan")?;
        let m:crate::image::PreparedDisc=serde_json::from_reader(std::io::BufReader::new(File::open(manifest)?))?;
        crate::image::validate_manifest(&m)?;
        number=number.max(receipt.number);labels.insert(receipt.label.to_ascii_lowercase());
        for f in m.files{prepared_sources.insert(key(&f.source));prepared_names.insert(f.archive.to_lowercase());prepared_hashes.insert((f.bytes,f.sha256.to_ascii_lowercase()));}
    }
    for a in additions{
        if prepared_sources.contains(&key(&a.entry.source))||prepared_names.contains(&a.entry.archive.to_lowercase())||a.entry.sha256.as_ref().is_some_and(|h|prepared_hashes.contains(&(a.entry.bytes,h.to_ascii_lowercase()))){
            bail!("Candidate overlaps prepared image evidence: {}",a.entry.archive);
        }
    }
    let mut capacities=p.capacities.clone();
    for d in &prior.discs{if let Some(i)=capacities.iter().position(|c|*c==d.capacity){capacities.remove(i);}}
    let last=*p.capacities.last().context("No configured capacity")?;
    if capacities.last()!=Some(&last){capacities.push(last);}
    let entries:Vec<_>=additions.iter().map(|a|a.entry.clone()).collect();
    let mut next=plan_mixed(&entries,&capacities,prior.reserve,prior.strategy)?;
    let pattern=&p.naming_pattern;
    if !pattern.contains("{n}")&&!pattern.contains("{n:03}")&&!pattern.contains("{n:04}"){bail!("Invalid disc naming pattern");}
    let dir=crate::image::project_image_directory(path,&p.storage)?;
    validate_append_image_directory(&dir)?;
    for d in &mut next.discs{
        number=number.checked_add(1).context("Disc number overflow")?;
        d.number=number;
        d.label=pattern.replace("{n:03}",&format!("{:03}",number)).replace("{n:04}",&format!("{:04}",number)).replace("{n}",&number.to_string());
        if !labels.insert(d.label.to_ascii_lowercase()){bail!("New disc label collides with existing or historical disc");}
    }
    editing::validate(&next)?;
    for d in &next.discs{
        let iso=dir.join(format!("{}.iso",d.label));
        let sidecar=crate::file_kind::Kind::Manifest.normalize(&iso)?;
        if occupied(&iso)?||occupied(&sidecar)?{bail!("New disc destination is occupied; retain existing image and inspect");}
    }
    Ok((next.discs,next.oversized))
}
pub fn propose_saved(path:&Path,expected:&str,reviewed:&Report)->Result<Proposal>{
    progress::checkpoint()?;
    let (p,rev)=crate::project::load_revision(path)?;
    if rev!=expected{bail!("Project changed; repeat refresh");}
    let mut candidates=clean_candidates(reviewed)?.peekable();
    if candidates.peek().is_none(){bail!("No candidate additions");}
    {
        let current=inspect_revision_snapshot(path,expected,&p)?;
        if !clean_candidates(&current)?.eq(clean_candidates(reviewed)?){bail!("Candidate list changed; repeat refresh");}
    }
    let history=bound_history(&p)?;
    let mut known=known_hashes(&p,&history);
    let mut additions=Vec::new();let mut held_duplicates=Vec::new();
    for candidate in candidates{
        progress::checkpoint()?;
        let mut e=candidate.clone();
        let modified=file_stamp(&e)?;
        // Explicit plan review binds content even when initial inventory scanning is metadata-only.
        {
            let hash=hash_candidate_at_stamp(&e,modified)?;
            if known.get(&e.bytes).is_some_and(|hashes|hashes.contains(&hash)){
                e.sha256=Some(hash);held_duplicates.push(e);continue;
            }
            known.entry(e.bytes).or_default().insert(hash.clone());
            e.sha256=Some(hash);
        }
        additions.push(Addition{entry:e,modified});
    }
    let (new_discs,unassigned)=append_plan(path,&p,&history,&additions)?;
    if crate::project::saved_revision_token(path)?!=expected{bail!("Project changed; repeat refresh");}
    progress::checkpoint()?;
    Ok(Proposal{revision:rev,additions,held_duplicates,new_discs,unassigned})
}
pub fn apply_saved(path:&Path,expected:&str,proposal:&Proposal)->Result<String>{
    progress::checkpoint()?;
    let (mut p,rev)=crate::project::load_revision(path)?;
    if rev!=expected||proposal.revision!=expected{bail!("Project changed; repeat refresh");}
    if proposal.additions.is_empty(){bail!("No reviewed additions");}
    // Re-read live metadata and history. Do not add newly discovered files
    // behind the user's back, even if they fit the same plan.
    {
        let current=inspect_revision_snapshot(path,expected,&p)?;
        let mut reviewed:Vec<_>=proposal.additions.iter().map(|a|&a.entry).chain(proposal.held_duplicates.iter()).map(|e|(e.archive.to_lowercase(),e)).collect();
        // Preserve the original stable natural archive-name ordering.
        reviewed.sort_by(|(ka,a),(kb,b)|natural_cmp_folded(&a.archive,&b.archive,ka,kb));
        if !reviewed_candidate_metadata_matches(reviewed.iter().map(|(_,e)|*e),clean_candidates(&current)?){bail!("Candidate list changed; repeat refresh");}
    }
    let history=bound_history(&p)?;
    let mut hashes=known_hashes(&p,&history);
    for a in &proposal.additions{
        progress::checkpoint()?;
        if file_stamp(&a.entry)?!=a.modified{bail!("Candidate modified since review: {}; repeat refresh",a.entry.archive);}
        let h=a.entry.sha256.as_ref().context("New checksum review required; repeat refresh")?;
        let live=hash_candidate_at_stamp(&a.entry,a.modified)?;
        if !live.eq_ignore_ascii_case(h){bail!("Candidate content changed since review: {}; repeat refresh",a.entry.archive);}
        if !hashes.entry(a.entry.bytes).or_default().insert(live.to_ascii_lowercase()){bail!("New matching archive history; repeat refresh");}
    }
    for e in &proposal.held_duplicates{
        progress::checkpoint()?;
        let h=e.sha256.as_ref().context("Held candidate checksum missing; repeat refresh")?;
        let live=hash_candidate(e)?;
        if !live.eq_ignore_ascii_case(h)||!hashes.get(&e.bytes).is_some_and(|set|set.contains(&live.to_ascii_lowercase())){bail!("Held candidate content or matching history changed since review: {}; repeat refresh",e.archive);}
    }
    let (discs,unassigned)=append_plan(path,&p,&history,&proposal.additions)?;
    if serde_json::to_value((&discs,&unassigned))?!=serde_json::to_value((&proposal.new_discs,&proposal.unassigned))?{bail!("Plan delta changed; repeat review");}
    let inventory=p.inventory.as_mut().context("Missing inventory")?;
    inventory.files.extend(proposal.additions.iter().map(|a|a.entry.clone()));
    sort_entries(&mut inventory.files);
    let plan=p.plan.as_mut().context("Missing plan")?;
    plan.discs.extend(discs);plan.oversized.extend(unassigned);
    p.validate()?;
    // Cancellation is honored before persistence, never during the atomic save.
    progress::checkpoint()?;
    crate::project::save_revision(path,expected,&p)
}

#[cfg(test)]
mod tests{
    use super::*;
    fn put(root:&Path,name:&str,data:&[u8]){std::fs::write(root.join(name),data).unwrap();}
    #[test]
    fn append_image_directory_validation_preserves_cancellation_and_identity(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let missing=t.path().join("missing");
        let file=t.path().join("file");
        std::fs::write(&file,b"existing").unwrap();
        let flag=Arc::new(AtomicBool::new(true));
        progress::cancellable(flag.clone(),||{
            assert!(validate_append_image_directory(&missing).unwrap_err().to_string().contains("cancelled"));
            assert!(validate_append_image_directory(t.path()).unwrap_err().to_string().contains("cancelled"));
        });
        flag.store(false,Ordering::Relaxed);
        progress::cancellable(flag,||{
            assert!(validate_append_image_directory(&missing).is_ok());
            assert!(validate_append_image_directory(t.path()).is_ok());
            assert!(validate_append_image_directory(&file).is_err());
            assert!(!missing.exists());
            assert_eq!(std::fs::read(&file).unwrap(),b"existing");
        });
    }
    #[test]
    fn physical_attribution_root_resolution_preserves_cancellation(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let missing=t.path().join("missing");
        let flag=Arc::new(AtomicBool::new(true));
        progress::cancellable(flag.clone(),||{
            assert!(resolve_attribution_root(&missing).unwrap_err().to_string().contains("cancelled"));
            assert!(physical_source_summary(&missing,"unused").unwrap_err().to_string().contains("cancelled"));
        });
        flag.store(false,Ordering::Relaxed);
        progress::cancellable(flag,||{
            assert_eq!(resolve_attribution_root(&missing).unwrap(),None);
            assert_eq!(resolve_attribution_root(t.path()).unwrap(),Some(t.path().canonicalize().unwrap()));
        });
    }
    #[test]
    fn refresh_identity_checks_distinguish_cancellation_from_unavailable_source(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let root=t.path().join("source");
        let child=root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let canonical=root.canonicalize().unwrap();
        let missing=root.join("missing");
        let flag=Arc::new(AtomicBool::new(true));
        progress::cancellable(flag.clone(),||{
            assert!(refresh_directory_available(&missing).unwrap_err().to_string().contains("cancelled"));
            assert!(refresh_root_matches(&missing,&canonical).unwrap_err().to_string().contains("cancelled"));
        });
        flag.store(false,Ordering::Relaxed);
        progress::cancellable(flag,||{
            assert!(refresh_directory_available(&child).unwrap());
            assert!(!refresh_directory_available(&missing).unwrap());
            assert!(refresh_root_matches(&root,&canonical).unwrap());
            assert!(!refresh_root_matches(&missing,&canonical).unwrap());
            assert!(!refresh_root_matches(&child,&canonical).unwrap());
            std::fs::remove_dir(&child).unwrap();
            assert!(!refresh_directory_available(&child).unwrap());
        });
    }
    #[test]
    fn selected_scan_and_folder_browse_honor_cancellation_before_io_and_during_walk(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();
        let missing=t.path().join("missing");
        let rules=[SourceSelectionRule{source:missing.clone(),relative:"excluded".into(),include:false}];
        let flag=Arc::new(AtomicBool::new(true));
        progress::cancellable(flag.clone(),||{
            assert!(scan_selected(std::slice::from_ref(&missing),&ScanOptions::default(),&rules).unwrap_err().to_string().contains("cancelled"));
            assert!(browse_subfolders(&missing).unwrap_err().to_string().contains("cancelled"));
        });
        assert!(browse_subfolders(&missing).is_err());
        let root=t.path().join("source");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        put(&root.join("a"),"one.bin",b"one");
        put(&root.join("b"),"two.bin",b"two");
        let rules=[SourceSelectionRule{source:root.clone(),relative:"b".into(),include:false}];
        flag.store(false,Ordering::Relaxed);
        let cancel=flag.clone();
        let cancelled=progress::cancellable(flag.clone(),||progress::scoped(move|event|{
            if event.stage=="Browsing source directories"{cancel.store(true,Ordering::Relaxed);}
        },||browse_subfolders(&root)));
        assert!(cancelled.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(browse_subfolders(&root).unwrap().len(),2);
        let inventory=scan_selected(std::slice::from_ref(&root),&ScanOptions::default(),&rules).unwrap();
        assert_eq!(inventory.files.len(),1);
        assert!(inventory.errors.is_empty());
        assert!(inventory.files[0].source.ends_with("a/one.bin"));
    }
    #[test]
    fn repeated_refresh_evidence_retains_conflict_and_recorded_flags(){
        let mut index=Index::default();
        let mut e=Entry{source:"fixture.bin".into(),archive:"Fixture.bin".into(),bytes:3,sha256:None};
        for _ in 0..1000{index.add(&e,false);}
        index.add(&e,true);
        assert_eq!(index.classify(&e),Kind::Recorded);
        assert_eq!((index.by_source.len(),index.by_archive.len()),(1,1));
        e.bytes=4;index.add(&e,false);e.bytes=3;
        assert_eq!(index.classify(&e),Kind::Changed);
        e.archive="Other.bin".into();index.add(&e,false);
        assert_eq!(index.classify(&e),Kind::Conflict);
        e.archive="Fixture.bin".into();
        assert_eq!(index.classify(&e),Kind::Conflict);
    }
    #[test]
    fn refresh_snapshot_reuse_preserves_report_and_revision_guard(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
        put(&root,"one.bin",b"1");
        let mut p=Project::default();p.sources=vec![root.clone()];p.refreshable_sources=vec![root.clone()];
        p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        let path=t.path().join("p.json.das");let rev=crate::project::save_new_revision(&path,&p).unwrap();
        let (snapshot,loaded)=crate::project::load_revision(&path).unwrap();assert_eq!(rev,loaded);
        put(&root,"two.bin",b"2");
        let normal=inspect_saved(&path,&rev).unwrap();
        let reused=inspect_revision_snapshot(&path,&rev,&snapshot).unwrap();
        assert_eq!(serde_json::to_value(normal).unwrap(),serde_json::to_value(reused).unwrap());
        assert!(inspect_revision_snapshot(&path,"wrong revision",&snapshot).is_err());
    }
    #[test]
    fn compact_refresh_index_matches_reference_classification(){
        // Compare against the original full-entry classification algorithm,
        // including conflicting evidence, duplicates and insertion order.
        let entry=|source:&str,archive:&str,bytes:u64|Entry{source:PathBuf::from(source),archive:archive.into(),bytes,sha256:Some("a".repeat(64))};
        let mut evidence=vec![(entry("one","A.bin",1),false),(entry("one","a.BIN",1),true),(entry("two","B.bin",2),false),(entry("two","B.bin",3),false),(entry("three","C.bin",3),false),(entry("three","D.bin",3),true),(entry("four","E.bin",4),false),(entry("five","e.BIN",4),false)];
        let reference=|rows:&[(Entry,bool)],e:&Entry|{
            let source=key(&e.source);let archive=e.archive.to_lowercase();
            if rows.iter().any(|(f,_)|f.archive.to_lowercase()==archive&&key(&f.source)!=source){return Kind::Conflict;}
            let old:Vec<_>=rows.iter().filter(|(f,_)|key(&f.source)==source).collect();
            if old.is_empty(){return Kind::New;}
            if old.iter().any(|(f,_)|f.archive.to_lowercase()!=archive){return Kind::Conflict;}
            if old.iter().any(|(f,_)|f.bytes!=e.bytes){return Kind::Changed;}
            if old.iter().any(|(_,recorded)|*recorded){Kind::Recorded}else{Kind::Known}
        };
        for _ in 0..2{
            let mut index=Index::default();for (e,r) in &evidence{index.add(e,*r);}
            assert_eq!(index.by_source.len(),5);assert_eq!(index.by_archive.len(),5);
            for source in ["one","two","three","four","five","new"]{
                for archive in ["A.bin","a.BIN","B.bin","C.bin","D.bin","E.bin","new.bin"]{
                    for bytes in 1..=5{let e=entry(source,archive,bytes);assert_eq!(index.classify(&e),reference(&evidence,&e));}
                }
            }
            evidence.reverse();
        }
        // Same input, same process, alternating construction order. Timings
        // are diagnostics, not flaky wall-clock acceptance thresholds.
        let evidence:Vec<_>=(0..44_000).map(|i|entry(&format!("root/{i}"),&format!("root/{i}.bin"),i)).collect();
        let mut compact_times=Vec::new();let mut reference_times=Vec::new();
        for pass in 0..3{
            let compact=||{
                let start=std::time::Instant::now();let mut index=Index::default();
                for e in &evidence{index.add(e,false);index.add(e,true);}
                let elapsed=start.elapsed();
                assert_eq!(index.by_source.len(),44_000);assert_eq!(index.by_archive.len(),44_000);
                assert!(evidence.iter().all(|e|index.classify(e)==Kind::Recorded));
                (elapsed,index)
            };
            let legacy=||{
                let start=std::time::Instant::now();
                let mut sources:HashMap<String,Vec<(Entry,bool)>>=HashMap::new();
                let mut archives:HashMap<String,HashSet<String>>=HashMap::new();
                for e in &evidence{for recorded in [false,true]{
                    let source=key(&e.source);
                    archives.entry(e.archive.to_lowercase()).or_default().insert(source.clone());
                    sources.entry(source).or_default().push((e.clone(),recorded));
                }}
                let elapsed=start.elapsed();
                assert_eq!(sources.len(),44_000);assert_eq!(archives.len(),44_000);
                assert_eq!(sources.values().map(Vec::len).sum::<usize>(),88_000);
                (elapsed,sources,archives)
            };
            let (compact_elapsed,legacy_elapsed)=if pass%2==0{
                let (c,idx)=compact();drop(idx);let (l,src,arc)=legacy();drop((src,arc));(c,l)
            }else{
                let (l,src,arc)=legacy();drop((src,arc));let (c,idx)=compact();drop(idx);(c,l)
            };
            compact_times.push(compact_elapsed.as_micros());reference_times.push(legacy_elapsed.as_micros());
        }
        compact_times.sort_unstable();reference_times.sort_unstable();
        println!("COMPACT_REFRESH_INDEX_COMPARISON identities=44000 evidence_rows=88000 trials=3 compact_median_us={} legacy_median_us={} compact_source_summaries=44000 legacy_owned_entries=88000",compact_times[1],reference_times[1]);
    }
    #[test]
    fn borrowed_candidate_comparison_preserves_metadata_and_order(){
        let a=Entry{source:PathBuf::from("a"),archive:"file2".into(),bytes:1,sha256:Some("a".repeat(64))};
        let b=Entry{source:PathBuf::from("b"),archive:"file10".into(),bytes:2,sha256:Some("b".repeat(64))};
        let mut live=vec![b.clone(),a.clone()];for e in &mut live{e.sha256=None;}sort_entries(&mut live);
        let mut refs=vec![(b.archive.to_lowercase(),&b),(a.archive.to_lowercase(),&a)];
        refs.sort_by(|(ka,a),(kb,b)|natural_cmp_folded(&a.archive,&b.archive,ka,kb));
        assert!(reviewed_candidate_metadata_matches(refs.iter().map(|(_,e)|*e),live.iter()));
        assert!(!reviewed_candidate_metadata_matches([&b,&a].into_iter(),live.iter()));
        assert!(!reviewed_candidate_metadata_matches([&a].into_iter(),live.iter()));
        live[1].bytes=3;assert!(!reviewed_candidate_metadata_matches([&a,&b].into_iter(),live.iter()));
        live[1].bytes=2;live[1].sha256=b.sha256.clone();assert!(!reviewed_candidate_metadata_matches([&a,&b].into_iter(),live.iter()));
    }
    #[test]
    fn reused_candidate_stamp_rejects_changed_metadata_and_matches_full_hash(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("candidate.bin");std::fs::write(&path,b"abc").unwrap();
        let entry=Entry{source:path.canonicalize().unwrap(),archive:"candidate.bin".into(),bytes:3,sha256:None};
        let stamp=file_stamp(&entry).unwrap();
        assert_eq!(hash_candidate_at_stamp(&entry,stamp).unwrap(),hash_candidate(&entry).unwrap());
        let wrong=stamp.checked_sub(std::time::Duration::from_secs(60)).unwrap();
        assert!(hash_candidate_at_stamp(&entry,wrong).is_err());
        std::fs::write(&path,b"abcd").unwrap();assert!(hash_candidate_at_stamp(&entry,stamp).is_err());
    }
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
    fn append_preserves_old_discs_and_history_and_rejects_stale_review(){
        let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
        put(&root,"original.bin",b"original");
        let path=t.path().join("project.json.das");
        crate::project::create_managed(&path,&Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&path).unwrap();
        p.sources=vec![root.clone()];p.refreshable_sources=p.sources.clone();p.hash=true;
        p.inventory=Some(scan(&p.sources,&ScanOptions{hash:true,..Default::default()}).unwrap());
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        p.plan.as_mut().unwrap().discs[0].locked=true;
        let before=serde_json::to_value(&p.plan.as_ref().unwrap().discs[0]).unwrap();
        let link=p.recording_history.clone().unwrap();let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
        put(&root,"copy.bin",b"original");put(&root,"new.bin",b"new");
        let report=inspect_saved(&path,&rev).unwrap();
        let proposal=propose_saved(&path,&rev,&report).unwrap();
        assert_eq!(proposal.additions.len(),1);assert_eq!(proposal.held_duplicates.len(),1);
        assert_eq!(proposal.new_discs[0].number,2);
        put(&root,"unreviewed.bin",b"extra");
        assert!(apply_saved(&path,&rev,&proposal).is_err());
        std::fs::remove_file(root.join("unreviewed.bin")).unwrap();
        let next=apply_saved(&path,&rev,&proposal).unwrap();
        let saved=crate::project::load(&path).unwrap();
        assert_eq!(saved.recording_history,Some(link));
        assert_eq!(serde_json::to_value(&saved.plan.as_ref().unwrap().discs[0]).unwrap(),before);
        assert_eq!(saved.plan.as_ref().unwrap().discs.len(),2);
        assert_eq!(saved.inventory.unwrap().files.len(),2);
        assert_ne!(next,rev);assert!(apply_saved(&path,&rev,&proposal).is_err());
    }
    #[test]
    fn same_stamp_mutation_of_addition_or_held_duplicate_rejects_without_save(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
        put(&root,"original.bin",b"original");
        let path=t.path().join("project.json.das");crate::project::create_managed(&path,&Project::default()).unwrap();
        let (mut p,rev)=crate::project::load_revision(&path).unwrap();
        p.sources=vec![root.clone()];p.refreshable_sources=p.sources.clone();p.hash=true;
        p.inventory=Some(scan(&p.sources,&ScanOptions{hash:true,..Default::default()}).unwrap());
        p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
        p.plan.as_mut().unwrap().discs[0].locked=true;
        let rev=crate::project::save_revision(&path,&rev,&p).unwrap();let before=std::fs::read(&path).unwrap();
        put(&root,"copy.bin",b"original");put(&root,"new.bin",b"new");
        let proposal=propose_saved(&path,&rev,&inspect_saved(&path,&rev).unwrap()).unwrap();
        assert_eq!(proposal.additions.len(),1);assert_eq!(proposal.held_duplicates.len(),1);
        for e in [&proposal.additions[0].entry,&proposal.held_duplicates[0]]{
            let stamp=file_stamp(e).unwrap();let original=std::fs::read(&e.source).unwrap();let mut changed=original.clone();changed[0]^=1;
            let write=|data:&[u8]|{std::fs::write(&e.source,data).unwrap();File::options().write(true).open(&e.source).unwrap().set_times(std::fs::FileTimes::new().set_modified(stamp)).unwrap();};
            write(&changed);assert_eq!(file_stamp(e).unwrap(),stamp);assert_ne!(hash_candidate(e).unwrap(),*e.sha256.as_ref().unwrap());
            let err=apply_saved(&path,&rev,&proposal).unwrap_err().to_string();assert!(err.contains("content"),"{err}");
            assert_eq!(std::fs::read(&path).unwrap(),before);assert_eq!(crate::project::load_revision(&path).unwrap().1,rev);
            write(&original);assert_eq!(file_stamp(e).unwrap(),stamp);
        }
        let flag=Arc::new(AtomicBool::new(false));let signal=flag.clone();
        let result=progress::scoped(move|e|{if e.stage=="Checking candidate file content"{signal.store(true,Ordering::Relaxed);}},||progress::cancellable(flag,||apply_saved(&path,&rev,&proposal)));
        assert!(result.unwrap_err().to_string().contains("cancelled"));assert_eq!(std::fs::read(&path).unwrap(),before);
        assert!(apply_saved(&path,"wrong",&proposal).is_err());assert_eq!(std::fs::read(&path).unwrap(),before);
        assert!(apply_saved(&path,&rev,&proposal).is_ok());
    }
    #[test]
    fn historical_and_path_collisions_are_not_new(){
        let mut idx=Index::default();
        let e=Entry{source:"file.bin".into(),archive:"folder/file.bin".into(),bytes:3,sha256:Some("a".repeat(64))};
        idx.add(&e,true);assert_eq!(idx.classify(&e),Kind::Recorded);
        let mut changed=e.clone();changed.bytes+=1;assert_eq!(idx.classify(&changed),Kind::Changed);
        let mut alias=e;alias.source="other.bin".into();assert_eq!(idx.classify(&alias),Kind::Conflict);
    }
}

#[cfg(test)]
#[test]
fn nested_policy_preserves_archive_names_and_static_siblings(){
    let t=tempfile::tempdir().unwrap();let root=t.path().join("tv");
    for folder in ["show/season1","show/season2","show2"]{std::fs::create_dir_all(root.join(folder)).unwrap();}
    for file in ["show/season1/one.txt","show/season2/two.txt","show2/three.txt"]{std::fs::write(root.join(file),file).unwrap();}
    let mut p=Project::default();p.sources=vec![root.clone()];
    p.subtree_refresh=vec![SubtreePolicy{source:root.clone(),relative:"show".into(),refresh:true},SubtreePolicy{source:root.clone(),relative:"show/season1".into(),refresh:false}];
    p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
    std::fs::write(root.join("show/season2/new.txt"),b"new").unwrap();
    std::fs::remove_file(root.join("show/season1/one.txt")).unwrap();
    std::fs::write(root.join("show2/other.txt"),b"other").unwrap();
    let report=inspect(&p).unwrap();
    assert_eq!(report.count(Kind::New),1);assert_eq!(report.count(Kind::Missing),0);
    assert_eq!(report.rows.iter().find(|r|r.kind==Kind::New).unwrap().entry.archive,"tv/show/season2/new.txt");
    let mut old=serde_json::to_value(&p).unwrap();old.as_object_mut().unwrap().remove("subtree_refresh");
    assert!(serde_json::from_value::<Project>(old).unwrap().subtree_refresh.is_empty());
    std::fs::remove_dir_all(root.join("show")).unwrap();
    let missing=inspect(&p).unwrap();assert_eq!(missing.count(Kind::Missing),0);assert!(!missing.warnings.is_empty());
    p.subtree_refresh.push(SubtreePolicy{source:root,relative:"../escape".into(),refresh:true});
    assert!(p.validate().is_err());
}

#[cfg(test)]
#[test]
fn folder_browse_and_policy_inheritance(){
    let t=tempfile::tempdir().unwrap();let root=t.path();
    for dir in ["show/s1","show/s10","other"]{std::fs::create_dir_all(root.join(dir)).unwrap();}
    std::fs::write(root.join("show/s1/file.txt"),b"x").unwrap();
    let rows=browse_subfolders(root).unwrap();assert_eq!(rows.len(),4);
    let rules=vec![SubtreePolicy{source:root.into(),relative:"show".into(),refresh:true},SubtreePolicy{source:root.into(),relative:"show/s1".into(),refresh:false}];
    assert!(!folder_refresh_state(root,Path::new("show/s1/file.txt"),false,&rules));
    assert!(folder_refresh_state(root,Path::new("show/s10/file.txt"),false,&rules));
    assert!(!folder_refresh_state(root,Path::new("other"),false,&rules));
}

#[cfg(test)]
#[test]
fn cancelled_folder_refresh_and_proposal_leave_saved_project_unchanged(){
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    let t=tempfile::tempdir().unwrap();let root=t.path().join("source");std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("old.bin"),b"old").unwrap();
    let path=t.path().join("project.json.das");
    crate::project::create_managed(&path,&Project::default()).unwrap();
    let (mut p,rev)=crate::project::load_revision(&path).unwrap();
    p.sources=vec![root.clone()];p.refreshable_sources=p.sources.clone();
    p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
    p.plan=Some(plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap());
    let rev=crate::project::save_revision(&path,&rev,&p).unwrap();
    let bytes=std::fs::read(&path).unwrap();
    std::fs::write(root.join("new.bin"),b"new file").unwrap();
    let flag=Arc::new(AtomicBool::new(false));let signal=flag.clone();
    let result=progress::scoped(move|e|{if e.stage=="Scanning source files"{signal.store(true,Ordering::Relaxed);}},||progress::cancellable(flag.clone(),||inspect_saved(&path,&rev)));
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(std::fs::read(&path).unwrap(),bytes);
    let report=inspect_saved(&path,&rev).unwrap();
    assert_eq!(report.count(Kind::New),1);
    let result=progress::cancellable(flag,||propose_saved(&path,&rev,&report));
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(std::fs::read(&path).unwrap(),bytes);
    assert!(propose_saved(&path,&rev,&report).is_ok());
}

#[cfg(test)]
#[test]
fn archive_selection_inherits_unloaded_children_and_reincludes_nested_files(){
    let t=tempfile::tempdir().unwrap();
    let source=t.path().join("Library");
    std::fs::create_dir_all(source.join("skip/keep")).unwrap();
    std::fs::write(source.join("base.bin"),b"a").unwrap();
    std::fs::write(source.join("skip/omit.bin"),b"b").unwrap();
    std::fs::write(source.join("skip/keep/new.bin"),b"c").unwrap();
    let mut rules=vec![];
    set_source_selection(&mut rules,&source,Path::new("skip"),false);
    set_source_selection(&mut rules,&source,Path::new("skip/keep"),true);
    assert!(source_partial(&source,Path::new(""),&rules));
    assert!(!source_selected(&source,Path::new("skip/unloaded.bin"),&rules));
    assert!(source_selected(&source,Path::new("skip/keep/unloaded.bin"),&rules));
    let roots=vec![source.clone()];
    let inv=scan_selected(&roots,&ScanOptions::default(),&rules).unwrap();
    assert!(inv.errors.is_empty());assert_eq!(inv.files.len(),2);
    assert!(inv.files.iter().any(|e|e.archive=="Library/skip/keep/new.bin"));
    assert!(scan_selected(&[source.clone(),source.join("skip")],&ScanOptions::default(),&rules).is_err());
    let mut p=Project::default();p.sources=roots;p.source_selection=rules.clone();
    p.refreshable_sources=p.sources.clone();p.inventory=Some(inv);
    let restored:Project=serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
    assert_eq!(restored.source_selection,rules);
    std::fs::write(source.join("skip/ignored.bin"),b"d").unwrap();
    std::fs::write(source.join("skip/keep/added.bin"),b"e").unwrap();
    let report=inspect(&restored).unwrap();
    assert!(report.rows.iter().any(|r|r.entry.archive=="Library/skip/keep/added.bin"));
    assert!(!report.rows.iter().any(|r|r.entry.archive.contains("ignored.bin")||r.entry.archive.contains("omit.bin")));
}

#[cfg(test)]
#[test]
fn physical_source_summary_keeps_same_named_roots_separate(){
    let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
    let a=root.join("a/Library");let b=root.join("b/Library");
    std::fs::create_dir_all(&a).unwrap();std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("one.bin"),b"a").unwrap();std::fs::write(b.join("two.bin"),b"bb").unwrap();
    let mut p=Project::default();p.sources=vec![a.clone(),b.clone()];
    p.inventory=Some(scan(&p.sources,&ScanOptions::default()).unwrap());
    let project=root.join("summary.json.das");let rev=crate::project::save_new_revision(&project,&p).unwrap();
    let totals=physical_source_summary(&project,&rev).unwrap();
    assert_eq!(totals.rows[0].2,SourceTotal{files:1,bytes:1});assert_eq!(totals.rows[1].2,SourceTotal{files:1,bytes:2});
    std::fs::rename(&b,root.join("missing")).unwrap();
    let totals=physical_source_summary(&project,&rev).unwrap();
    assert!(!totals.rows[1].1);assert_eq!(totals.ambiguous.files,2);
}
