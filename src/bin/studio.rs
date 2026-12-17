#![cfg_attr(target_os="windows", windows_subsystem="windows")]
use disc_archive::{plan_mixed,ScanOptions,Inventory,Plan,Strategy,MEDIA};
use disc_archive::{batch,editing};
use disc_archive::file_kind::Kind;
use eframe::egui;
use std::{path::{Path,PathBuf},sync::mpsc::{self,Receiver},fs::File,io::{BufReader,BufWriter,Write}};
#[derive(Clone,Debug)]
struct SourceCheckRow{instance:String,state:&'static str,counts:Option<disc_archive::media_inventory::SourceCounts>,detail:String}
impl SourceCheckRow{
    fn complete(&self)->bool{self.state=="Complete"&&self.counts.as_ref().is_some_and(|c|c.blocked==0)}
}
// UI-only cache; invalidated on every inventory replacement, even if
// the next inventory has the same length and search text.
#[derive(Default)]
struct InventoryFilter{
    query:String,
    rows:Vec<usize>,
    summary:Option<InventorySummary>,
    roots:Option<Vec<(String,usize,u64)>>,
}
struct InventorySummary{bytes:u64,all_hashed:bool}
impl InventorySummary{
    fn from_files(files:&[disc_archive::Entry])->Self{
        let mut bytes=0u64;let mut all_hashed=true;
        for f in files{bytes=bytes.saturating_add(f.bytes);all_hashed&=f.sha256.is_some();}
        Self{bytes,all_hashed}
    }
}
impl InventoryFilter{
    fn summary(&mut self,files:&[disc_archive::Entry])->&InventorySummary{
        self.summary.get_or_insert_with(||InventorySummary::from_files(files))
    }
    fn root_totals(&mut self,files:&[disc_archive::Entry])->&[(String,usize,u64)]{
        self.roots.get_or_insert_with(||{
            let mut totals=std::collections::BTreeMap::<&str,(usize,u64)>::new();
            for f in files{
                let root=f.archive.split('/').next().unwrap_or(&f.archive);
                let value=totals.entry(root).or_default();value.0+=1;value.1=value.1.saturating_add(f.bytes);
            }
            totals.into_iter().map(|(name,(count,bytes))|(name.to_owned(),count,bytes)).collect()
        })
    }
    fn refresh(&mut self,files:&[disc_archive::Entry],query:&str){
        let query=query.to_lowercase();
        if self.query==query{return;}
        self.rows.clear();
        if !query.is_empty(){
            self.rows.extend(files.iter().enumerate().filter_map(|(index,f)|f.archive.to_lowercase().contains(&query).then_some(index)));
        }
        self.query=query;
    }
    fn count(&self,len:usize)->usize{if self.query.is_empty(){len}else{self.rows.len()}}
    fn index(&self,row:usize)->usize{if self.query.is_empty(){row}else{self.rows[row]}}
}
struct HistoryUpdate{
    snapshot:disc_archive::jobs::Snapshot,
    catalog:Result<disc_archive::catalog::RecordedSummary,String>,
}
fn history_update(snapshot:disc_archive::jobs::Snapshot)->HistoryUpdate{
    let catalog=disc_archive::catalog::refresh_recorded(&snapshot.link).map_err(|e|format!("{e:#}"));
    HistoryUpdate{snapshot,catalog}
}
type PlannedUpdate=Result<disc_archive::catalog::PlannedSummary,String>;
fn planned_update(path:&std::path::Path,revision:&str)->PlannedUpdate{
    disc_archive::catalog::refresh_planned(path,revision).map_err(|e|format!("{e:#}"))
}
enum Work { Inventory(Inventory), MixedInventory(Inventory), Plan(Plan), Comparison(Vec<editing::Summary>), Duplicates(Vec<Vec<String>>), Saved(PathBuf,String,PlannedUpdate), SaveFailed(String), Exported(String), Project(PathBuf,disc_archive::project::Project,Result<Option<HistoryUpdate>,String>,String,PlannedUpdate), CatalogOpened(PathBuf,Vec<disc_archive::catalog::ProjectRow>), CatalogResults(Vec<disc_archive::catalog::Match>,usize,String,Option<i64>), CatalogImported(i64,Vec<disc_archive::catalog::ProjectRow>), CatalogLinked, ImageCreated(disc_archive::image::ImageReceipt,PathBuf,bool), ImageVerified(disc_archive::image::VerificationReceipt), ManifestSaved(PathBuf), Drives(disc_archive::optical::Discovery), DetectedCapacity(disc_archive::optical::Discovery,u64,Option<Plan>), MonitoredMedia(disc_archive::optical::Discovery,Result<Option<(u64,Option<Plan>)>,String>), MonitorFailed(String), Jobs(HistoryUpdate,String), BatchPreview(Vec<disc_archive::optical::BurnPreview>), BatchDone(Vec<disc_archive::batch::Outcome>,HistoryUpdate), RecordedResults(Vec<disc_archive::catalog::RecordedFile>,String,usize), PlannedResults(Vec<disc_archive::catalog::PlannedFile>,String,usize), Diagnostic(disc_archive::diagnostic::Report), ProjectAssignment(disc_archive::batch::Request), ReadyDiscs(Result<disc_archive::batch::Readiness,String>), SourceRefresh(disc_archive::refresh::Report), InitialMediaProposal(disc_archive::media_append::CombinedReview), InitialSourcesPrepared(String,Inventory,PlannedUpdate,Vec<SourceCheckRow>), CreatedAndChecked(Box<Work>,Box<Work>), SavedSourceSummary(String,Vec<SourceCheckRow>), PhysicalSourceSummary(String,disc_archive::refresh::PhysicalSourceSummary), FolderTree(PathBuf,Vec<PathBuf>), SourceChildren(PathBuf,Vec<(PathBuf,bool)>), ServiceProfile(disc_archive::media::ConnectionSettings), RefreshProposal(disc_archive::refresh::Proposal), MediaResult(disc_archive::media::ConnectionSettings,Result<MediaActionResult,String>), Error(String) }
#[derive(Clone,Copy,PartialEq,Eq)]
enum MediaAction{Store,Delete,Test,Discover,Review,Load}
enum MediaActionResult{Message(&'static str),Version(disc_archive::media_api::Version),Library(disc_archive::media_api::LibraryDiscovery),Browse(ParentTrees,Option<u64>),Snapshot(disc_archive::media_inventory::View,Option<String>),Match(disc_archive::media_match::MatchReport),MediaProposal(disc_archive::media_append::Proposal),VersionReview(disc_archive::media_append::VersionReview),VersionProposal(disc_archive::media_append::VersionProposal),ProjectAudit(Vec<disc_archive::media_inventory::AuditRow>),ScopeCompare(PathBuf,String,disc_archive::media::Scope,disc_archive::media_api::ScopeComparison)}
fn media_scope_rows(files:&[disc_archive::media_api::MediaFile])->Vec<(String,bool)>{
    media_path_rows(files.iter().map(|f|f.remote_path.as_str()))
}
fn media_path_rows<'a>(paths:impl IntoIterator<Item=&'a str>)->Vec<(String,bool)>{
    // Index rows by backend-compatible identity, but retain display spelling.
    // Equivalent Windows directory names must not create parallel branches.
    let mut rows=std::collections::BTreeMap::<String,(String,bool)>::new();
    for path in paths{
        let path=path.replace('\\',"/");
        // A trailing separator is an identity alias, not an extra tree level.
        let path=path.trim_end_matches('/').to_owned();
        let key=owner_expansion_key(&path);
        rows.entry(key).and_modify(|entry|entry.1=false).or_insert((path.clone(),false));
        let mut current=path.as_str();
        while let Some((parent,_))=current.rsplit_once('/'){
            if parent.is_empty()||parent.ends_with(':')||(parent.starts_with("//")&&parent[2..].split('/').count()<2){break;}
            rows.entry(owner_expansion_key(parent)).or_insert_with(||(parent.to_owned(),true));
            current=parent;
        }
        // Avoid unbounded GUI row allocation; an over-limit view is not a complete selection.
        if rows.len()>500_000{return vec![];}
    }
    let mut rows:Vec<_>=rows.into_values().collect();
    rows.sort_by(|a,b|a.0.cmp(&b.0));
    rows
}
/// Compute display order only on load/expand changes, never once per frame.
/// Exact parent strings avoid prefix collisions such as Season 1 vs Season 10.
fn visible_media_rows(rows:&[(String,bool)],collapsed:&std::collections::BTreeSet<String>)->Vec<(usize,usize)>{
    visible_media_rows_by(rows,|path|collapsed.contains(path))
}
fn visible_media_rows_by(rows:&[(String,bool)],is_collapsed:impl Fn(&str)->bool)->Vec<(usize,usize)>{
    let index:std::collections::HashMap<String,usize>=rows.iter().enumerate().map(|(i,(p,_))|(owner_expansion_key(p),i)).collect();
    let mut children:Vec<Vec<usize>>=vec![vec![];rows.len()];let mut roots=vec![];
    for (i,(path,_)) in rows.iter().enumerate(){
        if let Some(parent)=path.rsplit_once('/').and_then(|(p,_)|index.get(&owner_expansion_key(p))).copied(){children[parent].push(i);}else{roots.push(i);}
    }
    let mut stack:Vec<(usize,usize)>=roots.into_iter().rev().map(|i|(i,0)).collect();
    let mut visible=vec![];
    while let Some((i,depth))=stack.pop(){
        visible.push((i,depth));
        if !is_collapsed(&rows[i].0){stack.extend(children[i].iter().rev().map(|&j|(j,depth+1)));}
    }
    visible
}
type ParentTrees=std::collections::BTreeMap<u64,Vec<(String,bool)>>;
type OwnerPathCollapse=std::collections::BTreeMap<u64,std::collections::BTreeSet<String>>;
// Expansion identity follows the backend path semantics across browse
// replacements: Windows/UNC spelling changes must not reopen a folder.
fn owner_expansion_key(path:&str)->String{
    let normalized=path.replace('\\',"/");
    let trimmed=normalized.trim_end_matches('/');
    if normalized.starts_with("//")||normalized.as_bytes().get(1)==Some(&b':'){
        trimmed.to_lowercase()
    }else{trimmed.to_owned()}
}
fn owner_path_collapsed(state:&OwnerPathCollapse,id:u64,path:&str)->bool{
    state.get(&id).is_some_and(|paths|paths.contains(&owner_expansion_key(path)))
}
fn toggle_owner_path(state:&mut OwnerPathCollapse,id:u64,path:&str){
    let paths=state.entry(id).or_default();
    let key=owner_expansion_key(path);
    if !paths.remove(&key){paths.insert(key);}
    if paths.is_empty(){state.remove(&id);}
}
#[derive(Clone,Copy,Hash)]
enum LibraryTreeRow{Root(usize),Parent(usize),Path{parent:u64,row:usize,depth:usize}}
fn build_parent_trees(records:Vec<(u64,String)>)->anyhow::Result<ParentTrees>{
    let mut grouped:std::collections::BTreeMap<u64,Vec<String>>=Default::default();
    let mut seen=std::collections::HashMap::new();
    for (id,path) in records{
        let key=owner_expansion_key(&path);
        if seen.insert(key,id).is_some_and(|previous|previous!=id){anyhow::bail!("A media file path is shared by multiple library IDs; narrow the browse scope before selecting paths");}
        grouped.entry(id).or_default().push(path);
    }
    let mut total=0usize;let mut trees=ParentTrees::new();
    for (id,paths) in grouped{
        disc_archive::progress::checkpoint()?;
        let rows=media_path_rows(paths.iter().map(String::as_str));
        if rows.is_empty(){anyhow::bail!("Media tree exceeded row limit");}
        total=total.saturating_add(rows.len());
        if total>500_000{anyhow::bail!("Media tree exceeds 500000 rows; narrow the selected libraries");}
        trees.insert(id,rows);
    }
    Ok(trees)
}
// Merge one explicitly loaded branch without discarding successful siblings.
fn merge_parent_branch(current:&mut ParentTrees,id:u64,mut branch:ParentTrees)->anyhow::Result<()>{
    if branch.keys().any(|v|*v!=id){anyhow::bail!("Unexpected library branch ownership");}
    let rows=branch.remove(&id).unwrap_or_default();
    let total=current.iter().filter(|(k,_)|**k!=id).map(|(_,v)|v.len()).sum::<usize>().saturating_add(rows.len());
    if total>500_000{anyhow::bail!("Media tree exceeds 500000 cached rows");}
    let identity=owner_expansion_key;
    let paths:std::collections::HashSet<_>=rows.iter().filter(|(_,directory)|!*directory).map(|(p,_)|identity(p)).collect();
    if current.iter().filter(|(k,_)|**k!=id).any(|(_,rows)|rows.iter().any(|(p,directory)|!*directory&&paths.contains(&identity(p)))){
        anyhow::bail!("A file path is shared by multiple library IDs; retain previous loaded branches");
    }
    current.insert(id,rows);Ok(())
}
fn unified_library_rows(library:&disc_archive::media_api::LibraryDiscovery,groups:&[Vec<usize>],trees:&ParentTrees,root_collapsed:&std::collections::BTreeSet<usize>,parent_collapsed:&std::collections::BTreeSet<u64>,path_collapsed:&OwnerPathCollapse)->Vec<LibraryTreeRow>{
    let mut rows=vec![];
    for (group,parents) in groups.iter().enumerate(){
        if group==library.roots.len()&&parents.is_empty(){continue;}
        rows.push(LibraryTreeRow::Root(group));
        if root_collapsed.contains(&group){continue;}
        for &index in parents{
            let item=&library.parents[index];rows.push(LibraryTreeRow::Parent(index));
            if parent_collapsed.contains(&item.id){continue;}
            if let Some(tree)=trees.get(&item.id){
                // Suppress redundant ancestors above the API parent path. If a file
                // is outside that path, preserve its full branch under its actual ID.
                let depths=item.path.as_deref().and_then(|p|disc_archive::media::relative_media_depths(p,tree.iter().map(|(path,_)|path.as_str())).ok());
                let under_parent=depths.as_ref().is_some_and(|depths|tree.iter().zip(depths).all(|((_,is_dir),depth)|*is_dir||depth.is_some()));
                // A previously visible ancestor can become hidden when a
                // refreshed branch moves entirely under its advertised owner.
                // Hidden ancestors must not suppress visible descendants.
                let visible=visible_media_rows_by(tree,|path|{
                    if under_parent&&item.path.as_deref().is_some_and(|folder|
                        disc_archive::media::path_within(folder,path).unwrap_or(false)){
                        return false;
                    }
                    owner_path_collapsed(path_collapsed,item.id,path)
                });
                for (row,depth) in visible{
                    let depth=if under_parent{
                        match depths.as_ref().and_then(|v|v[row]){
                            Some(n) if n>0=>n-1,
                            _=>continue,
                        }
                    }else{depth};
                    rows.push(LibraryTreeRow::Path{parent:item.id,row,depth});
                }
            }
        }
    }
    rows
}
fn combined_count_exceeds(selected:&std::collections::BTreeSet<u64>,ready:&[u64],limit:usize)->bool{
    selected.iter().copied().chain(ready.iter().copied()).collect::<std::collections::BTreeSet<_>>().len()>limit
}
fn local_service_profile_library(create:bool)->anyhow::Result<PathBuf>{
    let base=std::env::var_os("LOCALAPPDATA").ok_or_else(||anyhow::anyhow!("LOCALAPPDATA is unavailable; use portable service profile import/export"))?;
    disc_archive::media::service_profile_library(&PathBuf::from(base),create)
}
fn editable_field(ui:&mut egui::Ui,value:&mut String,hint:&str)->bool{
    let response=ui.add(egui::TextEdit::singleline(value).hint_text(hint));
    editable_menu(ui,&response,value);
    response.changed()
}
fn editable_menu(_ui:&mut egui::Ui,response:&egui::Response,value:&str){
    response.context_menu(|ui|{
        let selected=egui::TextEdit::load_state(ui.ctx(),response.id).is_some_and(|s|!s.cursor.is_empty());
        if ui.add_enabled(selected,egui::Button::new("Cut")).clicked(){response.request_focus();ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestCut);ui.close_menu();}
        if ui.add_enabled(selected,egui::Button::new("Copy")).clicked(){response.request_focus();ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestCopy);ui.close_menu();}
        if ui.button("Paste").clicked(){response.request_focus();ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);ui.close_menu();}
        if ui.add_enabled(!value.is_empty(),egui::Button::new("Select all")).clicked(){
            if let Some(mut state)=egui::TextEdit::load_state(ui.ctx(),response.id){
                state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0),egui::text::CCursor::new(value.chars().count()))));
                state.store(ui.ctx(),response.id);
            }
            response.request_focus();ui.close_menu();
        }
        if ui.add_enabled(!value.is_empty(),egui::Button::new("Copy entire field")).clicked(){ui.ctx().copy_text(value.to_owned());ui.close_menu();}
    });
}
fn copyable_label(ui:&mut egui::Ui,text:String){
    ui.label(&text).context_menu(|ui|{
        if ui.button("Copy text").clicked(){ui.ctx().copy_text(text.clone());ui.close_menu();}
    });
}
fn media_filter_changes_allowed(included:&std::collections::BTreeSet<String>,excluded:&std::collections::BTreeSet<String>,empty:bool)->bool{
    included.is_empty()&&excluded.is_empty()&&!empty
}
fn same_media_path(a:&str,b:&str)->bool{
    disc_archive::media::path_within(a,b).unwrap_or(false)&&disc_archive::media::path_within(b,a).unwrap_or(false)
}
// Removing the last filter from one side of an intersection changes it
// into an unrestricted dimension. Require the explicit reset control.
fn library_filter_toggle_allowed(restricted:bool,checked:bool,count:usize,other_count:usize)->bool{
    !restricted&&!(checked&&count==1&&other_count>0)
}
fn media_rule_selected(path:&str,included:&std::collections::BTreeSet<String>,excluded:&std::collections::BTreeSet<String>)->bool{
    let depth=|p:&str|p.replace('\\',"/").split('/').filter(|x|!x.is_empty()).count()+1;
    let best=included.iter().filter(|p|disc_archive::media::path_within(path,p).unwrap_or(false)).map(|p|depth(p)).max().unwrap_or(0);
    best>0&&!excluded.iter().any(|p|disc_archive::media::path_within(path,p).unwrap_or(false)&&depth(p)>=best)
}
fn media_action_allowed(c:&disc_archive::media::ConnectionSettings,action:MediaAction,http:bool,delete:bool)->bool{
    match action{MediaAction::Store|MediaAction::Load=>true,MediaAction::Delete=>delete,
        MediaAction::Test|MediaAction::Discover|MediaAction::Review=>c.base_url.starts_with("https://")||http}
}
fn check_saved_media(path:&std::path::Path,revision:&str,c:&disc_archive::media::ConnectionSettings)->anyhow::Result<()>{
    let (project,actual)=disc_archive::project::load_revision(path)?;
    if actual!=revision||!project.media_connections.contains(c){anyhow::bail!("Saved project or connection changed; reopen before accessing media manager");}
    Ok(())
}
// Metadata-only browsing can use draft scope, but never draft endpoint
// authorization. Existing project identity takes precedence over registry.
fn check_inline_browse(project:Option<&(PathBuf,String)>,registered:Option<&(PathBuf,disc_archive::media::RegisteredService)>,c:&disc_archive::media::ConnectionSettings,allow_http:bool)->anyhow::Result<()>{
    use disc_archive::media::{ServiceProfile,ServiceRegistry};
    c.validate()?;
    if c.base_url.starts_with("http://")&&!allow_http{anyhow::bail!("Explicit HTTP authorization required before browsing");}
    if let Some((path,revision))=project{
        let (p,actual)=disc_archive::project::load_revision(path)?;
        if actual!=*revision{anyhow::bail!("Project revision changed; reopen before browsing");}
        if let Some(saved)=p.media_connections.iter().find(|v|v.instance.eq_ignore_ascii_case(&c.instance)){
            if ServiceProfile::from_connection(saved)!=ServiceProfile::from_connection(c){
                anyhow::bail!("Saved provider identity or mappings differ; review and save the connection first");
            }
            if c.base_url.starts_with("http://")&&!p.media_http_trust.iter().any(|t|t.matches(c)){
                anyhow::bail!("Save project HTTP authorization before browsing this existing provider");
            }
            return Ok(());
        }
    }
    let (base,reviewed)=registered.ok_or_else(||anyhow::anyhow!("New provider must match a saved application service"))?;
    reviewed.connection()?;
    if reviewed.profile!=ServiceProfile::from_connection(c)||!ServiceRegistry::load_for_review(base)?.services.contains(reviewed){
        anyhow::bail!("Application service changed; reload and review before browsing");
    }
    if c.base_url.starts_with("http://")&&!reviewed.http_trust.as_ref().is_some_and(|t|t.matches(c)){
        anyhow::bail!("Authorize this exact HTTP service in application settings first");
    }
    Ok(())
}
/// Project-local UI cache. Bind to the exact project connection snapshot;
/// cached API metadata and unsaved rules never modify project data.
struct InlineTree{
    saved:disc_archive::media::ConnectionSettings,
    rules:Option<disc_archive::media::HierarchyRules>,
    library:Option<disc_archive::media_api::LibraryDiscovery>,
    groups:Vec<Vec<usize>>, trees:ParentTrees,
    roots:std::collections::BTreeSet<usize>, parents:std::collections::BTreeSet<u64>,
    paths:OwnerPathCollapse, rows:Vec<LibraryTreeRow>, status:String,
}
fn picker_label(ui:&egui::Ui,value:&str,reserve:f32)->String{
    // Conservative character budget for proportional fonts; full text
    // remains available on hover and in the existing copy menu.
    let limit=((ui.available_width()-reserve).max(48.)/9.).floor() as usize;
    let mut chars=value.chars();
    let prefix:String=chars.by_ref().take(limit).collect();
    if chars.next().is_some(){format!("{prefix}...")}else{prefix}
}
impl InlineTree{
    // Render one virtualized row against this provider's exact cache.
    fn row_ui(&mut self,ui:&mut egui::Ui,index:usize,can_browse:bool)->(Option<u64>,bool,bool){
        let Some(rules)=self.rules.as_mut() else{return (None,false,false);};
        let Some(library)=&self.library else{return (None,false,false);};
        let Some(row)=self.rows.get(index).copied() else{return (None,false,false);};
        let mut rebuild=false;let mut branch_request=None;let mut changed=false;
                ui.push_id(("hierarchy",row),|ui|ui.horizontal(|ui|{ui.set_min_height(26.);
                    match row{
                        LibraryTreeRow::Root(group)=>{
                            if ui.small_button(if self.roots.contains(&group){">"}else{"v"}).clicked(){if !self.roots.remove(&group){self.roots.insert(group);}rebuild=true;}
                            if let Some(root)=library.roots.get(group){
                                let (effective,partial)=rules.root_checkbox_state(root,library.parents.iter().filter_map(|item|item.path.as_deref().map(|p|(item.id,p))));
                                let mut checked=effective&&!partial;
                                let label=picker_label(ui,root,32.);let response=ui.add(egui::Checkbox::new(&mut checked,label).indeterminate(partial)).on_hover_text(root);if response.changed(){
                                    changed=true;rules.set_listed_root(root,checked,library.parents.iter().filter_map(|item|item.path.as_deref().map(|p|(item.id,p))));
                                }
                            }else{ui.label("Other / unadvertised root");}
                        }
                        LibraryTreeRow::Parent(index)=>{
                            let item=&library.parents[index];
                            ui.add_space(20.);
                            let loaded=self.trees.contains_key(&item.id);
                            if ui.add_enabled(loaded||can_browse,egui::Button::new(if !loaded||self.parents.contains(&item.id){">"}else{"v"}).small()).clicked(){
                                if !loaded{branch_request=Some(item.id);}else{if !self.parents.remove(&item.id){self.parents.insert(item.id);}rebuild=true;}
                            }
                            let (effective,partial)=rules.parent_checkbox_state(item.id,item.path.as_deref());
                            let mut checked=effective&&!partial;
                            let label=picker_label(ui,&item.title,32.);let response=ui.add(egui::Checkbox::new(&mut checked,label).indeterminate(partial)).on_hover_text(&item.title);
                            if response.changed(){changed=true;rules.set_parent(item.id,item.path.as_deref(),checked);}
                            response.context_menu(|ui|{if ui.button("Copy title").clicked(){ui.ctx().copy_text(item.title.clone());ui.close_menu();}if let Some(path)=&item.path{if ui.button("Copy path").clicked(){ui.ctx().copy_text(path.clone());ui.close_menu();}}});
                        }
                        LibraryTreeRow::Path{parent,row,depth}=>{
                            let(path,directory)=&self.trees[&parent][row];ui.add_space(((40+depth.min(24)*16) as f32).min(ui.available_width()/3.));
                            if *directory{if ui.small_button(if owner_path_collapsed(&self.paths,parent,path){">"}else{"v"}).clicked(){toggle_owner_path(&mut self.paths,parent,path);rebuild=true;}}else{ui.add_space(20.);}
                            let (effective,partial)=rules.path_checkbox_state(parent,path);let mut checked=effective&&!partial;
                            let name=path.rsplit('/').next().unwrap_or(path);
                            let label=picker_label(ui,name,32.);let response=ui.add(egui::Checkbox::new(&mut checked,label).indeterminate(partial)).on_hover_text(path);
                            if response.changed(){changed=true;rules.set_path(parent,path,checked);}
                            response.context_menu(|ui|{if ui.button("Copy path").clicked(){ui.ctx().copy_text(path.clone());ui.close_menu();}});
                        }
                    }
                }));

        (branch_request,changed,rebuild)
    }
    fn rebuild(&mut self){
        self.rows=self.library.as_ref().map(|library|unified_library_rows(library,&self.groups,&self.trees,&self.roots,&self.parents,&self.paths)).unwrap_or_default();
    }
}
// Segment offsets avoid allocating a provider ID or copying media data for
// every flattened row. Only the viewport intersection is rendered.
type LocalPickerRows=std::sync::Arc<Vec<(PathBuf,bool,usize)>>;
enum PickerSpan{
    LocalGroup(bool),LocalRows(LocalPickerRows),Services,Provider(String),Media(String,usize),
}
impl PickerSpan{
    fn len(&self)->usize{match self{Self::LocalRows(rows)=>rows.len(),Self::Media(_,n)=>*n,_=>1}}
}
fn picker_visible_spans(spans:&[PickerSpan],range:std::ops::Range<usize>)->Vec<(usize,std::ops::Range<usize>)>{
    let mut offset=0usize;let mut visible=vec![];
    for (i,span) in spans.iter().enumerate(){
        let end=offset.saturating_add(span.len());
        let lo=range.start.max(offset);let hi=range.end.min(end);
        if lo<hi{visible.push((i,lo-offset..hi-offset));}
        offset=end;if offset>=range.end{break;}
    }
    visible
}
struct Studio {
    settings_open:bool,
    wizard:Option<Box<Studio>>,
    wizard_step:usize,
    wizard_rendered_step:Option<usize>,
    legacy_review_scroll_reset:bool,
    wizard_previous_focus:Option<egui::Id>,
    wizard_saving:bool,
    wizard_cancel_pending:bool,
    picker_focus:Option<String>,
    inline_expanded:std::collections::BTreeSet<String>,
    inline_cache:std::collections::BTreeMap<String,InlineTree>,
    local_browser_roots:Vec<PathBuf>,
    local_browser_cache:std::collections::BTreeMap<PathBuf,Vec<(PathBuf,bool)>>,
    local_browser_open:std::collections::BTreeSet<PathBuf>,
    local_picker_rows:[Option<LocalPickerRows>;2],
    source_groups_collapsed:std::collections::BTreeSet<bool>,
    source_check:Option<(String,Vec<SourceCheckRow>)>,
    combined_hold:Option<disc_archive::media_append::CombinedHold>, hold_filter:String,
    hold_exclude:Option<Vec<disc_archive::media_append::ReviewHold>>,
    hold_selected:std::collections::BTreeSet<(String,u64)>,
    pending_mapping:Option<(String,disc_archive::media::ConnectionSettings,disc_archive::media::RegisteredService)>,
    scope_comparison:Option<(PathBuf,String,disc_archive::media::ConnectionSettings,disc_archive::media::Scope,disc_archive::media_api::ScopeComparison)>,
    physical_summary:Option<(String,disc_archive::refresh::PhysicalSourceSummary)>,
    global_registry:Option<disc_archive::media::ServiceRegistry>, legacy_review:Option<(disc_archive::media::LegacyMigrationReview,Vec<String>)>, global_draft:Option<disc_archive::media::ConnectionSettings>, global_edit_id:Option<String>, global_http:bool, global_selected:std::collections::BTreeSet<String>, global_whole:std::collections::BTreeSet<String>, global_selection_dirty:bool, global_provider_expanded:bool, global_registry_attempted:bool, library_inline_id:Option<String>, global_remove_confirm:bool, 
    burn_requests:Vec<disc_archive::batch::Request>, burn_previews:Vec<disc_archive::optical::BurnPreview>, burn_confirm:bool, burn_progress:Option<Receiver<(String,disc_archive::optical::BurnStage,std::time::Instant)>>, burn_stages:std::collections::BTreeMap<String,disc_archive::optical::BurnStage>, burn_outcomes:Vec<disc_archive::batch::Outcome>,
    drives:Option<disc_archive::optical::Discovery>,
    storage:disc_archive::storage::Settings, planning_recorder:Option<String>, storage_report:Option<String>,
    follow_media:bool, auto_replan_media:bool, media_checked:Option<std::time::Instant>, media_message:String,
    journal_path:Option<PathBuf>, jobs:Vec<disc_archive::jobs::Job>,
    history_link:Option<disc_archive::jobs::Link>, history_records:Vec<disc_archive::jobs::ArchiveRecord>, history_error:Option<String>, job_selection:Option<i64>, job_recorder:String, reconcile_note:String, reconcile_confirm:bool, verify_confirm:bool,
    diagnostic_file:String,diagnostic_report:Option<disc_archive::diagnostic::Report>,
    sources:Vec<PathBuf>, refreshable_sources:Vec<PathBuf>, subtree_refresh:Vec<disc_archive::refresh::SubtreePolicy>, source_selection:Vec<disc_archive::refresh::SourceSelectionRule>, folder_tree:Option<(PathBuf,Vec<PathBuf>)>, folder_collapsed:std::collections::BTreeSet<PathBuf>, folder_visible:Vec<usize>, refresh_report:Option<disc_archive::refresh::Report>, refresh_proposal:Option<disc_archive::refresh::Proposal>, manual_archive:Vec<disc_archive::manual_archive::Mark>, manual_filter:String, manual_note:String, manual_confirm:bool, shared_history_path:Option<PathBuf>, media_connections:Vec<disc_archive::media::ConnectionSettings>, media_http_trust:Vec<disc_archive::media::HttpTrust>, media_retry_seconds:Option<u16>, media_appended:Vec<disc_archive::Entry>, media_provenance:Vec<disc_archive::media_append::Provenance>, media_relocations:Vec<disc_archive::media_append::Relocation>, media_version_proposal:Option<disc_archive::media_append::VersionProposal>, media_version_confirm:bool, media_instance:String, media_service:disc_archive::media::Service, media_url:String, media_mappings:Vec<(String,String)>, media_config_open:bool, media_remove_confirm:bool, media_scope_open:bool, media_hierarchy:Option<disc_archive::media::HierarchyRules>, media_scope_all:bool, media_scope_roots:String, media_scope_ids:String, media_scope_paths:std::collections::BTreeSet<String>, media_scope_excluded:std::collections::BTreeSet<String>, media_scope_empty:bool, media_tree_rows:Vec<(String,bool)>, media_tree_visible:Vec<(usize,usize)>, media_tree_collapsed:std::collections::BTreeSet<String>, media_owner_path_collapsed:OwnerPathCollapse, media_library:Option<disc_archive::media_api::LibraryDiscovery>, media_library_groups:Vec<Vec<usize>>, media_parent_trees:ParentTrees, media_parent_collapsed:std::collections::BTreeSet<u64>, media_unified_rows:Vec<LibraryTreeRow>, media_library_collapsed:std::collections::BTreeSet<usize>, media_library_page:usize, media_preview:String, media_http:bool, media_delete:bool, media_result:Option<disc_archive::media_inventory::Snapshot>, media_result_stale:bool, media_result_status:String, media_result_filter:String, media_result_page:usize, media_observation_id:Option<i64>, media_unresolved:Vec<disc_archive::media_inventory::PendingChange>, media_history:Vec<disc_archive::media_inventory::PendingChange>, media_show_ack:bool, media_selected:std::collections::BTreeSet<u64>, media_queue:Vec<disc_archive::media_append::Selection>, media_audit:Vec<disc_archive::media_inventory::AuditRow>, media_audit_page:usize, media_version_review:Option<disc_archive::media_append::VersionReview>, media_change_page:usize, media_match:Option<disc_archive::media_match::MatchReport>, media_proposal:Option<disc_archive::media_append::Proposal>, media_apply_confirm:bool, media_ack_confirm:bool, source_text:String, extensions:String, exclusions:String, hash:bool,
    capacities:String, reserve:String, strategy:Strategy, inventory:Option<Inventory>, plan:Option<Plan>,
    comparison:Vec<editing::Summary>, worker:Option<Receiver<Work>>, status:String, selected:Option<usize>,
    activity:Option<std::sync::Arc<std::sync::Mutex<disc_archive::progress::Snapshot>>>, activity_started:Option<std::time::Instant>, media_cancel:Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pass_samples:std::sync::Arc<std::sync::Mutex<Vec<disc_archive::progress::PassSample>>>,
    readiness:Option<Result<disc_archive::batch::Readiness,String>>,
    burn_passes:std::collections::BTreeMap<String,Vec<disc_archive::progress::PassSample>>,
    burn_meters:std::collections::BTreeMap<String,disc_archive::progress::Snapshot>,
    pattern:String, move_path:String, destination:usize, search:String, planner_folder:Option<String>, tab:usize,
    inventory_stale:bool, inventory_search:String, inventory_filter:InventoryFilter, duplicate_groups:Vec<Vec<String>>, dirty:bool, close_prompt:bool, exit_authorized:bool,
    project_name:String, project_path:Option<PathBuf>, project_revision:Option<String>, autosave_due:Option<std::time::Instant>, autosave_blocked:bool, status_error:bool,
    prepared_images:Vec<PathBuf>, image_disc:usize, image_receipt:Option<disc_archive::image::ImageReceipt>, image_receipt_recovered:bool, verify_receipt:Option<disc_archive::image::VerificationReceipt>, image_path:Option<PathBuf>, manifest_path:Option<PathBuf>,
    recorded_catalog:Option<Result<disc_archive::catalog::RecordedSummary,String>>, recorded_term:String, recorded_rows:Vec<disc_archive::catalog::RecordedFile>, recorded_query:Option<String>, recorded_offset:usize, recorded_next:bool,
    planned_catalog:Option<PlannedUpdate>,planned_term:String,planned_rows:Vec<disc_archive::catalog::PlannedFile>,planned_query:Option<String>,planned_offset:usize,planned_next:bool,
    catalog_path:Option<PathBuf>, catalog_projects:Vec<disc_archive::catalog::ProjectRow>, catalog_rows:Vec<disc_archive::catalog::Match>, catalog_term:String, catalog_project:Option<i64>, catalog_offset:usize, catalog_has_next:bool, catalog_query:Option<(String,Option<i64>)>,
}
impl Default for Studio {
    fn default()->Self{Self{settings_open:false,wizard:None,wizard_step:0,wizard_rendered_step:None,legacy_review_scroll_reset:false,wizard_previous_focus:None,wizard_saving:false,wizard_cancel_pending:false,picker_focus:None,inline_expanded:Default::default(),inline_cache:Default::default(),local_browser_roots:vec![],local_browser_cache:Default::default(),local_browser_open:Default::default(),local_picker_rows:Default::default(),source_groups_collapsed:Default::default(),source_check:None,combined_hold:None,hold_filter:String::new(),hold_exclude:None,hold_selected:Default::default(),pending_mapping:None,scope_comparison:None,physical_summary:None,global_registry:None,legacy_review:None,global_draft:None,global_edit_id:None,global_http:false,global_selected:Default::default(),global_whole:Default::default(),global_selection_dirty:false,global_provider_expanded:true,global_registry_attempted:false,library_inline_id:None,global_remove_confirm:false,burn_requests:vec![],burn_previews:vec![],burn_confirm:false,burn_progress:None,burn_stages:Default::default(),burn_outcomes:vec![],drives:None,storage:Default::default(),planning_recorder:None,storage_report:None,follow_media:false,auto_replan_media:false,media_checked:None,media_message:String::new(),journal_path:None,jobs:vec![],history_link:None,history_records:vec![],history_error:None,job_selection:None,job_recorder:String::new(),reconcile_note:String::new(),reconcile_confirm:false,verify_confirm:false,diagnostic_file:String::new(),diagnostic_report:None,sources:vec![],refreshable_sources:vec![],subtree_refresh:vec![],source_selection:vec![],folder_tree:None,folder_collapsed:Default::default(),folder_visible:vec![],refresh_report:None,refresh_proposal:None,manual_archive:vec![],manual_filter:String::new(),manual_note:String::new(),manual_confirm:false,shared_history_path:None,media_connections:vec![],media_http_trust:vec![],media_retry_seconds:None,media_appended:vec![],media_provenance:vec![],media_relocations:vec![],media_version_proposal:None,media_version_confirm:false,media_instance:String::new(),media_service:disc_archive::media::Service::Sonarr,media_url:String::new(),media_mappings:vec![(String::new(),String::new())],media_config_open:false,media_remove_confirm:false,media_scope_open:false,media_hierarchy:None,media_scope_all:true,media_scope_roots:String::new(),media_scope_ids:String::new(),media_scope_paths:Default::default(),media_scope_excluded:Default::default(),media_scope_empty:false,media_tree_rows:vec![],media_tree_visible:vec![],media_tree_collapsed:Default::default(),media_owner_path_collapsed:Default::default(),media_library:None,media_library_groups:vec![],media_parent_trees:Default::default(),media_parent_collapsed:Default::default(),media_unified_rows:vec![],media_library_collapsed:Default::default(),media_library_page:0,media_preview:String::new(),media_http:false,media_delete:false,media_result:None,media_result_stale:false,media_result_status:String::new(),media_result_filter:String::new(),media_result_page:0,media_observation_id:None,media_unresolved:vec![],media_history:vec![],media_show_ack:false,media_selected:Default::default(),media_queue:vec![],media_audit:vec![],media_audit_page:0,media_version_review:None,media_change_page:0,media_match:None,media_proposal:None,media_apply_confirm:false,media_ack_confirm:false,source_text:String::new(),extensions:String::new(),exclusions:String::new(),hash:false,
        capacities:"50000000000".into(),reserve:"50000000".into(),strategy:Strategy::Hybrid,inventory:None,plan:None,comparison:vec![],
        worker:None,activity:None,activity_started:None,media_cancel:None,pass_samples:Default::default(),readiness:None,burn_passes:Default::default(),burn_meters:Default::default(),status:"Add files or folders to begin.".into(),selected:None,pattern:"DISC_{n:03}".into(),move_path:String::new(),destination:1,search:String::new(),planner_folder:None,tab:11,inventory_stale:false,inventory_search:String::new(),inventory_filter:InventoryFilter::default(),duplicate_groups:vec![],dirty:false,close_prompt:false,exit_authorized:false,project_name:"Untitled archive".into(),project_path:None,project_revision:None,autosave_due:None,autosave_blocked:false,status_error:false,prepared_images:vec![],image_disc:1,image_receipt:None,image_receipt_recovered:false,verify_receipt:None,image_path:None,manifest_path:None,recorded_catalog:None,recorded_term:String::new(),recorded_rows:vec![],recorded_query:None,recorded_offset:0,recorded_next:false,planned_catalog:None,planned_term:String::new(),planned_rows:vec![],planned_query:None,planned_offset:0,planned_next:false,catalog_path:None,catalog_projects:vec![],catalog_rows:vec![],catalog_term:String::new(),catalog_project:None,catalog_offset:0,catalog_has_next:false,catalog_query:None}}
}
fn caps(text:&str)->anyhow::Result<Vec<u64>> {let v=text.split(',').map(|s|s.trim().parse::<u64>()).collect::<Result<Vec<_>,_>>()?;Ok(v)}
fn save_new<T:serde::Serialize>(path:PathBuf,value:&T)->anyhow::Result<()>{
    let mut f=BufWriter::new(File::options().write(true).create_new(true).open(path)?);
    serde_json::to_writer_pretty(&mut f,value)?;f.flush()?;Ok(())
}
fn source_directory_children(path:&std::path::Path)->anyhow::Result<Vec<(PathBuf,bool)>>{
    fn safe(meta:&std::fs::Metadata)->bool{
        if meta.file_type().is_symlink(){return false;}
        #[cfg(windows)]{use std::os::windows::fs::MetadataExt;if meta.file_attributes()&0x400!=0{return false;}}
        true
    }
    let mut is_file=false;
    for ancestor in path.ancestors().filter(|p|!p.as_os_str().is_empty()){
        let meta=std::fs::symlink_metadata(ancestor)?;
        if !safe(&meta){anyhow::bail!("Unsafe or redirected source path");}
        if ancestor==path&&meta.is_file(){is_file=true;}
        else if !meta.is_dir(){anyhow::bail!("Unsafe or redirected source directory");}
    }
    if is_file{return Ok(Vec::new());}
    let mut rows=Vec::new();
    for entry in std::fs::read_dir(path)?{
        disc_archive::progress::checkpoint()?;
        let entry=entry?;let meta=std::fs::symlink_metadata(entry.path())?;
        if !safe(&meta)||(!meta.is_dir()&&!meta.is_file()){continue;}
        if rows.len()>=20_000{anyhow::bail!("Directory exceeds browse limit; select the folder or a narrower root");}
        rows.push((entry.path(),meta.is_dir()));
    }
    rows.sort_by(|a,b|b.1.cmp(&a.1).then_with(||a.0.cmp(&b.0)));Ok(rows)
}
fn is_unc_source(path:&std::path::Path)->bool{
    let value=path.to_string_lossy().replace('\\',"/");
    value.starts_with("//?/UNC/")||value.to_ascii_lowercase().starts_with("//?/unc/")||(value.starts_with("//")&&!value.starts_with("//?/")&&!value.starts_with("//./"))
}
fn source_group_roots(selected:&[PathBuf],browse:&[PathBuf],network:bool)->Vec<PathBuf>{
    let mut roots:Vec<_>=selected.iter().chain(browse).filter(|p|is_unc_source(p)==network).cloned().collect();
    roots.sort_by(|a,b|a.components().count().cmp(&b.components().count()).then_with(||a.cmp(b)));roots.dedup();roots
}
fn source_group_state(selected:&[PathBuf],browse:&[PathBuf],rules:&[disc_archive::refresh::SourceSelectionRule],network:bool)->(bool,bool,usize){
    let roots=source_group_roots(selected,browse,network);
    let all=!roots.is_empty()&&roots.iter().all(|path|selected.iter().filter(|p|path.starts_with(p)).min_by_key(|p|p.components().count()).is_some_and(|root|{
        let relative=path.strip_prefix(root).unwrap_or(Path::new(""));
        disc_archive::refresh::source_selected(root,relative,rules)&&!disc_archive::refresh::source_partial(root,relative,rules)
    }));
    let any=selected.iter().any(|p|is_unc_source(p)==network);
    (all,any&&!all,roots.len())
}
fn source_browser_rows(selected:&[PathBuf],browse:&[PathBuf],cache:&std::collections::BTreeMap<PathBuf,Vec<(PathBuf,bool)>>,open:&std::collections::BTreeSet<PathBuf>,network:bool)->Vec<(PathBuf,bool,usize)>{
    let roots=source_group_roots(selected,browse,network);
    let mut stack:Vec<_>=roots.into_iter().rev().map(|p|(p,true,0usize)).collect();
    let mut seen=std::collections::BTreeSet::new();
    let mut rows=Vec::new();
    while let Some((path,dir,depth))=stack.pop(){
        if rows.len()>=100_000{break;}
        if !seen.insert(path.clone()){continue;}
        if dir&&depth<64&&open.contains(&path){
            if let Some(children)=cache.get(&path){stack.extend(children.iter().rev().map(|(p,d)|(p.clone(),*d,depth+1)));}
        }
        rows.push((path,dir,depth));
    }
    rows
}
fn gb(n:u64)->String{
    if n<1000{format!("{n} B")}else if n<1_000_000{format!("{:.2} KB",n as f64/1e3)}else if n<1_000_000_000{format!("{:.2} MB",n as f64/1e6)}else if n<1_000_000_000_000{format!("{:.2} GB",n as f64/1e9)}else{format!("{:.2} TB",n as f64/1e12)}
}
#[cfg(test)]
#[test]
fn adaptive_archive_sizes(){assert_eq!(gb(54),"54 B");assert_eq!(gb(1500),"1.50 KB");assert_eq!(gb(700_000_000),"700.00 MB");assert_eq!(gb(4_700_000_000),"4.70 GB");assert_eq!(gb(2_000_000_000_000),"2.00 TB");}
fn initial_sources_work(path:&std::path::Path,rev:&str,draft:disc_archive::project::Project)->anyhow::Result<Work>{
    disc_archive::progress::checkpoint()?;
            let (revision,inventory)=disc_archive::media_append::save_initial_scan(path,rev,draft.clone())?;
            use disc_archive::media_inventory as inv;
            let mut rows=Vec::new();
            match inv::begin_group(path,&revision,&draft.media_connections){
                Err(e)=>{for c in &draft.media_connections{rows.push(SourceCheckRow{instance:c.instance.clone(),state:"Not checked",counts:None,detail:format!("Cannot register provider checks: {e}")});}}
                Ok(attempts)=>{
                    for (c,attempt) in draft.media_connections.iter().zip(&attempts){
                        if disc_archive::progress::checkpoint().is_err(){
                            let detail=match inv::fail(attempt){Ok(())=>"Cancelled before provider request; previous observation retained".into(),Err(e)=>format!("Cancelled; could not close attempt: {e}")};
                            rows.push(SourceCheckRow{instance:c.instance.clone(),state:"Skipped",counts:None,detail});continue;
                        }
                        let result=(||->anyhow::Result<inv::Snapshot>{
                            #[cfg(windows)]{
                                use disc_archive::media_api as api;
                                let trusted=draft.media_http_trust.iter().any(|t|t.matches(c));
                                let key=api::load_key(c)?;let mut get=api::WindowsGet::new(c,key,trusted)?;
                                inv::refresh(attempt,&mut get)
                            }
                            #[cfg(not(windows))]{let _=(c,attempt);anyhow::bail!("Media manager connection requires Windows");}
                        })();
                        match result{
                            Ok(snapshot)=>rows.push(SourceCheckRow{instance:c.instance.clone(),state:"Complete",counts:Some(inv::SourceCounts::from_snapshot(&snapshot)),detail:String::new()}),
                            Err(e)=>{
                                let cancelled=disc_archive::progress::checkpoint().is_err();
                                let detail=match inv::fail(attempt){Ok(())=>format!("{e}; prior complete observation retained if available"),Err(close)=>format!("{e}; attempt closure failed: {close}")};
                                rows.push(SourceCheckRow{instance:c.instance.clone(),state:if cancelled{"Cancelled"}else{"Failed"},counts:None,detail});
                            }
                        }
                    }
                }
            }
            let catalog=planned_update(path,&revision);
            Ok(Work::InitialSourcesPrepared(revision,inventory,catalog,rows))

}
// After a successful atomic save, reload is completion, not cancellable review.
// Report the durable outcome even if the reload itself fails.
fn reload_committed_project(path:PathBuf,revision:String)->anyhow::Result<Work>{
    disc_archive::progress::stage("Project saved; reloading");
    disc_archive::progress::cancellable(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),||{
        match open_project_work(path.clone()){
            Ok(Work::Project(p,project,history,actual,catalog)) if actual==revision=>Ok(Work::Project(p,project,history,actual,catalog)),
            Ok(_)=>anyhow::bail!("Project was saved at {}; revision changed before reload. Reopen the project.",path.display()),
            Err(e)=>anyhow::bail!("Project was saved at {}; reload failed: {e:#}. Reopen the project.",path.display()),
        }
    })
}
fn open_project_work(path:PathBuf)->anyhow::Result<Work>{
    let (project,revision)=disc_archive::project::load_revision(&path)?;
    let history=project.recording_history.as_ref().map(|link|link.snapshot().map(history_update)).transpose().map_err(|e|format!("{e:#}"));
    let catalog=planned_update(&path,&revision);
    Ok(Work::Project(path,project,history,revision,catalog))
}
impl Studio{
    fn apply_history(&mut self,update:HistoryUpdate){
        self.readiness=None;
        let HistoryUpdate{snapshot,catalog}=update;
        self.recorded_catalog=Some(catalog);self.recorded_rows.clear();self.recorded_query=None;self.recorded_offset=0;self.recorded_next=false;
        if self.history_link.as_ref()!=Some(&snapshot.link){self.dirty=true;}
        self.journal_path=Some(snapshot.link.path.clone());
        self.jobs=snapshot.jobs();self.history_records=snapshot.records;
        self.history_link=Some(snapshot.link);self.history_error=None;
        self.invalidate_burn_preview();
    }
    fn archive_history_ui(&self,ui:&mut egui::Ui){
        ui.heading("Project disc history");
        if let Some(link)=&self.history_link{ui.label(link.path.display().to_string());}
        if let Some(error)=&self.history_error{ui.colored_label(ui.visuals().error_fg_color,format!("Linked history unavailable: {error}. Restore original journal; writing disabled."));}
        if self.history_records.is_empty(){ui.label("No recording attempts loaded. Planned files are not archived.");}
        let written=self.history_records.iter().filter(|r|r.job.state=="written_unverified").count();
        let verified=self.history_records.iter().filter(|r|r.job.verification_status.as_deref()==Some("content_verified")).count();
        ui.label(format!("{written} written discs | {verified} with successful latest readback"));
        for record in &self.history_records{
            ui.collapsing(format!("#{} {} - {}",record.job.id,record.job.label,job_display_status(&record.job.state,record.job.verification_status.as_deref(),record.job.reconciliation.is_some())),|ui|{
                ui.label(format!("Image SHA-256: {}",record.job.sha256));
                if let Some(m)=&record.manifest{
                    ui.label(format!("{} files",m.files.len()));
                    egui::ScrollArea::vertical().id_salt(("history_files",record.job.id)).max_height(180.).show_rows(ui,22.,m.files.len(),|ui,range|{
                        for i in range{let f=&m.files[i];ui.label(format!("{} | {}",f.archive,gb(f.bytes)));}
                    });
                }else{ui.colored_label(ui.visuals().warn_fg_color,"No bound manifest; inspect journal before continuing");}
            });
        }
    }
    fn invalidate_burn_preview(&mut self){
        self.burn_previews.clear();
        self.burn_confirm=false;
    }
    fn refresh_drive_snapshot(&mut self,ctx:&egui::Context){
        self.drives=None;
        self.invalidate_burn_preview();
        self.verify_confirm=false;
        self.job_recorder.clear();
        self.spawn_named(ctx,"Detecting optical recorders",move||Ok(Work::Drives(disc_archive::optical::discover()?)));
    }
    fn media_reserve(&self)->Option<u64>{
        self.plan.as_ref().map(|p|p.reserve).or_else(||self.reserve.trim().parse().ok())
    }
    fn monitored_capacity(&self)->Option<u64>{
        self.drives.as_ref().zip(self.planning_recorder.as_ref()).zip(self.media_reserve())
            .and_then(|((d,id),reserve)|disc_archive::optical::planning_capacity(d,id,reserve).ok())
    }
    fn auto_replan_allowed(&self)->bool{
        self.prepared_images.is_empty()&&self.image_receipt.is_none()&&self.verify_receipt.is_none()&&self.image_path.is_none()
            &&self.manifest_path.is_none()&&self.burn_requests.is_empty()&&self.journal_path.is_none()
            &&self.jobs.is_empty()&&self.burn_outcomes.is_empty()&&self.history_link.is_none()
    }
    fn monitor_media(&mut self,ctx:&egui::Context){
        use std::time::{Duration,Instant};
        if !self.follow_media||self.tab!=1||self.close_prompt||self.exit_authorized{return;}
        let Some(id)=self.planning_recorder.clone() else{return;};
        let interval=Duration::from_secs(15);
        let remaining=self.media_checked.map(|t|interval.saturating_sub(t.elapsed())).unwrap_or_default();
        if !remaining.is_zero(){ctx.request_repaint_after(remaining);return;}
        if self.worker.is_some(){ctx.request_repaint_after(Duration::from_secs(1));return;}
        let reserve=self.media_reserve();
        let auto=self.auto_replan_media&&self.auto_replan_allowed();
        let old=self.plan.clone();
        let current=self.capacities.clone();
        let strategy=self.strategy;
        let pattern=self.pattern.clone();
        self.media_checked=Some(Instant::now());
        self.spawn_named(ctx,"Checking inserted media",move||{
            let d=match disc_archive::optical::discover(){
                Ok(d)=>d,Err(e)=>return Ok(Work::MonitorFailed(format!("{e:#}")))
            };
            let proposed=(||->anyhow::Result<Option<(u64,Option<Plan>)>>{
                let bytes=disc_archive::optical::planning_capacity(&d,&id,reserve.ok_or_else(||anyhow::anyhow!("Invalid planner reserve"))?)?;
                if let Some(p)=old.as_ref(){
                    if auto && (current!=bytes.to_string()||p.discs.iter().any(|disc|!disc.locked&&disc.capacity!=bytes)){
                        return Ok(Some((bytes,Some(editing::replan(p,&[bytes],strategy,Some(&pattern))?))));
                    }
                    Ok(None)
                }else if current!=bytes.to_string(){Ok(Some((bytes,None)))}
                else{Ok(None)}
            })().map_err(|e|format!("{e:#}"));
            Ok(Work::MonitoredMedia(d,proposed))
        });
    }
    fn apply_monitored_media(&mut self,d:disc_archive::optical::Discovery,proposed:Result<Option<(u64,Option<Plan>)>,String>){
        self.drives=Some(d);
        self.invalidate_burn_preview();self.verify_confirm=false;
        match proposed{
            Ok(Some((bytes,plan)))=>{
                self.capacities=bytes.to_string();self.dirty=true;self.comparison.clear();
                if let Some(p)=plan{
                    self.selected=p.discs.first().map(|d|d.number);self.planner_folder=None;self.move_path.clear();
                    self.strategy=p.strategy;self.plan=Some(p);
                    self.media_message=format!("Media changed: {} writable. Unlocked assignments replanned; review them before creating images.",gb(bytes));
                }else{self.media_message=format!("Planning capacity updated to {} writable.",gb(bytes));}
            }
            Ok(None)=>{
                self.media_message=match self.monitored_capacity(){
                    Some(bytes)=>format!("{} writable. Review existing plan if capacity differs.",gb(bytes)),
                    None=>"No eligible current medium; existing plan retained.".into()
                };
            }
            Err(e)=>{self.media_message=format!("Media not applied: {e}. Existing settings and plan retained.");}
        }
        self.status="Media inspection complete (no physical writing)".into();
    }
    fn invalidate_local_picker(&mut self){self.local_picker_rows=[None,None];}
    fn cached_local_picker(&mut self,network:bool)->LocalPickerRows{
        let slot=usize::from(network);
        if let Some(rows)=&self.local_picker_rows[slot]{return rows.clone();}
        let rows=std::sync::Arc::new(source_browser_rows(&self.sources,&self.local_browser_roots,&self.local_browser_cache,&self.local_browser_open,network));
        self.local_picker_rows[slot]=Some(rows.clone());rows
    }
    fn source_changed(&mut self){
        self.invalidate_local_picker();
        self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;
        self.folder_tree=None;self.folder_collapsed.clear();self.folder_visible.clear();
        self.refresh_report=None;self.refresh_proposal=None;
        self.dirty=true;
        self.inventory_stale=self.inventory.is_some();
        self.comparison.clear();
        self.duplicate_groups.clear();
    }
    fn add(&mut self,p:PathBuf){
        if self.plan.is_some(){self.status="Close the existing plan before changing sources.".into();return;}
        if !self.sources.contains(&p){
            if self.sources.iter().any(|root|p.starts_with(root)||root.starts_with(&p))&&!self.source_selection.is_empty(){
                self.status="Overlapping source roots require explicit reconciliation before using subtree selections.".into();self.status_error=true;return;
            }
            self.sources.push(p);self.source_changed();
        }
    }
    fn replace_inventory(&mut self,inventory:Option<Inventory>){
        self.inventory=inventory;
        self.inventory_filter=InventoryFilter::default();
    }
    // One readiness predicate for rendering and dispatch. Confirmation is
    // never transferred across a stale revision or unsaved source draft.
    fn media_proposal_workspace(&self)->Option<usize>{
        self.media_proposal.as_ref().map(|p|if p.initial{0}else{13})
    }
    fn media_proposal_row_count(proposal:&disc_archive::media_append::Proposal)->usize{
        proposal.additions.len()+proposal.new_discs.len()+proposal.unassigned.len()
    }
    fn media_proposal_row(proposal:&disc_archive::media_append::Proposal,index:usize)->Option<String>{
        let n=proposal.additions.len();let discs=proposal.new_discs.len();
        if index<n{let a=&proposal.additions[index];Some(format!("Addition: {} | {}",a.entry.archive,gb(a.entry.bytes)))}
        else if index-n<discs{let d=&proposal.new_discs[index-n];Some(format!("New disc {}: {} | {} files | {} / {}",d.number,d.label,d.files.len(),gb(d.estimated_used),gb(d.capacity)))}
        else{proposal.unassigned.get(index-n-discs).map(|e|format!("Unassigned: {} | {}",e.archive,gb(e.bytes)))}
    }
    fn media_proposal_review_ui(&mut self,ui:&mut egui::Ui)->bool{
            let mut apply_request=false;let mut discard_proposal=false;
            let can_confirm=self.synchronize_media_confirmation();
            let blocker=self.media_proposal_blocker();
            if let Some(proposal)=&self.media_proposal{
                let review=|ui:&mut egui::Ui|{
                    ui.heading("Review proposed disc assignments");
                    ui.strong(format!("{} additions | {} new discs | {} unassigned",proposal.additions.len(),proposal.new_discs.len(),proposal.unassigned.len()));
                    ui.weak("Review the proposed assignments. Nothing is added to the archive until you explicitly apply.");
                    if !proposal.unassigned.is_empty(){ui.colored_label(ui.visuals().warn_fg_color,"Unassigned files are not on any proposed disc. Review them before approving this plan.");}
                    ui.weak("Disc sizes include estimated filesystem overhead. Additions list media candidates; disc file counts also include local files for initial archives.");
                    if let Some(reason)=blocker{ui.colored_label(ui.visuals().warn_fg_color,format!("Apply unavailable: {reason}"));}
                    egui::ScrollArea::vertical().id_salt("media_proposal_details").max_height(300.).show_rows(ui,24.,Self::media_proposal_row_count(proposal),|ui,range|{
                        for index in range{
                            let Some(text)=Self::media_proposal_row(proposal,index)else{continue;};
                            let response=ui.add_sized([ui.available_width(),24.],egui::Label::new(&text).truncate()).on_hover_text(&text);
                            response.context_menu(|ui|{if ui.button("Copy text").clicked(){ui.ctx().copy_text(text.clone());ui.close_menu();}});
                        }
                    });
                    ui.add_enabled(can_confirm,egui::Checkbox::new(&mut self.media_apply_confirm,if proposal.initial{"Confirm reviewed initial archive plan"}else{"Confirm reviewed append-only plan"}));
                    ui.horizontal_wrapped(|ui|{
                        if ui.add_enabled(can_confirm&&self.media_apply_confirm,primary_button(ui,if proposal.initial{"Apply reviewed initial archive"}else{"Apply reviewed media proposal"})).clicked(){apply_request=true;}
                        if ui.add_enabled(self.worker.is_none(),egui::Button::new("Discard proposal")).clicked(){discard_proposal=true;}
                    });
                };
                if proposal.initial{ui.group(review);}else{
                    egui::Window::new("Review proposed disc assignments").id(egui::Id::new("media_proposal_window")).resizable(true).show(ui.ctx(),review);
                }
            }
            if discard_proposal{self.discard_media_proposal();apply_request=false;}
        apply_request
    }
    fn media_proposal_blocker(&self)->Option<&'static str>{
        let Some(p)=&self.media_proposal else{return Some("No prepared proposal");};
        if self.project_path.is_none()||self.project_revision.as_ref()!=Some(&p.revision){return Some("Saved project revision changed; prepare a fresh proposal");}
        if self.initial_source_drafts_pending(){return Some("Apply or discard pending source selection drafts first");}
        if self.dirty{return Some("Unsaved project changes; save and review again");}
        if self.media_result_stale{return Some("Source observation is stale; review again");}
        if self.worker.is_some(){return Some("Wait for the current operation to finish");}
        if !self.burn_requests.is_empty(){return Some("Clear pending recording authorization before applying");}
        if self.exit_authorized||self.close_prompt{return Some("Project is closing");}
        None
    }
    fn media_proposal_ready(&self)->bool{
        self.media_proposal_blocker().is_none()
    }
    fn synchronize_media_confirmation(&mut self)->bool{
        let ready=self.media_proposal_ready();
        if !ready{self.media_apply_confirm=false;}
        ready
    }
    fn discard_media_proposal(&mut self)->bool{
        if self.worker.is_some()||self.media_proposal.is_none(){return false;}
        self.media_proposal=None;self.media_apply_confirm=false;
        self.status="Proposal discarded; selections and archive unchanged".into();
        self.status_error=false;true
    }
    fn take_confirmed_media_proposal(&mut self)->Option<(PathBuf,disc_archive::media_append::Proposal)>{
        if !self.synchronize_media_confirmation()||!self.media_apply_confirm{return None;}
        let path=self.project_path.clone()?;
        let proposal=self.media_proposal.take()?;
        self.media_apply_confirm=false;Some((path,proposal))
    }
    fn initial_review_ready(&self)->bool{
        if self.plan.is_some()||self.media_connections.is_empty()||self.dirty||self.initial_source_drafts_pending()
            ||self.project_path.is_none()||self.project_revision.is_none()||self.worker.is_some()
            ||!self.burn_requests.is_empty()||!self.mixed_local_ready(){return false;}
        let Some((revision,rows))=&self.source_check else{return false;};
        if self.project_revision.as_ref()!=Some(revision)||rows.len()!=self.media_connections.len(){return false;}
        // Exact provider membership, not just a matching number of rows.
        // Complete observations with file issues are eligible for the
        // explicit metadata review, which can produce an actionable hold.
        self.media_connections.iter().all(|c|rows.iter().filter(|row|row.instance==c.instance&&row.state=="Complete"&&row.counts.is_some()).count()==1)
    }
    fn inventory_ready(&self)->bool{
        !self.inventory_stale&&self.inventory.as_ref().is_some_and(|i|!i.files.is_empty()&&i.errors.is_empty())
    }
    // An explicitly scanned but empty local selection is valid for a
    // mixed proposal containing media files. Local-only planning still
    // requires a nonempty inventory.
    fn mixed_local_ready(&self)->bool{
        !self.inventory_stale&&(self.sources.is_empty()||self.inventory.as_ref().is_some_and(|i|i.errors.is_empty()))
    }
    fn select_browser_parent(&mut self,path:PathBuf){
        // Choosing a parent covers its selected descendant roots as well.
        // Do not silently discard distinct refresh policy or selection rules.
        let descendants:Vec<_>=self.sources.iter().filter(|p|**p!=path&&p.starts_with(&path)).cloned().collect();
        if descendants.is_empty(){self.add(path);return;}
        if self.plan.is_some()||descendants.iter().any(|p|self.refreshable_sources.contains(p)||self.subtree_refresh.iter().any(|r|&r.source==p)||self.source_selection.iter().any(|r|&r.source==p)){
            self.status="Selected descendants have independent policies. Remove or reconcile them explicitly before selecting their parent.".into();self.status_error=true;return;
        }
        self.sources.retain(|p|!descendants.contains(p));self.sources.push(path);self.source_changed();
        self.status="Parent selected; descendant roots consolidated. Rescan to review archive paths.".into();
    }
    // Apply a whole category atomically over the explicitly known roots.
    // Refuse to consolidate independent selected roots with refresh policy.
    // Checking a mixed category explicitly clears its selection exclusions.
    fn set_source_group(&mut self,network:bool,include:bool)->anyhow::Result<()>{
        if self.plan.is_some(){anyhow::bail!("Close the existing plan before changing sources");}
        let roots=source_group_roots(&self.sources,&self.local_browser_roots,network);
        if roots.is_empty(){return Ok(());}
        let old_group:Vec<_>=self.sources.iter().filter(|p|is_unc_source(p)==network).cloned().collect();
        let mut next:Vec<_>=self.sources.iter().filter(|p|is_unc_source(p)!=network).cloned().collect();
        if include{
            let mut chosen:Vec<PathBuf>=Vec::new();
            for path in &roots{if !chosen.iter().any(|p|path.starts_with(p)){chosen.push(path.clone());}}
            for old in &old_group{
                if !chosen.contains(old)&&(self.refreshable_sources.contains(old)||self.subtree_refresh.iter().any(|r|&r.source==old)||self.source_selection.iter().any(|r|&r.source==old)){
                    anyhow::bail!("An overlapping selected root has independent policies; reconcile it explicitly before selecting the group");
                }
            }
            next.extend(chosen);
        }
        let mut selection=self.source_selection.clone();selection.retain(|r|is_unc_source(&r.source)!=network);
        let mut refresh=self.refreshable_sources.clone();refresh.retain(|r|next.contains(r));
        let mut subtree=self.subtree_refresh.clone();subtree.retain(|r|next.contains(&r.source));
        disc_archive::refresh::validate_selection(&next,&selection)?;
        disc_archive::refresh::validate_policies(&next,&subtree)?;
        // Keep explicitly known roots available after deselection; no filesystem access.
        for root in roots{if !self.local_browser_roots.contains(&root){self.local_browser_roots.push(root);self.invalidate_local_picker();}}
        if self.sources!=next||self.source_selection!=selection||self.refreshable_sources!=refresh||self.subtree_refresh!=subtree{
            self.sources=next;self.source_selection=selection;self.refreshable_sources=refresh;self.subtree_refresh=subtree;self.source_changed();
        }
        Ok(())
    }
    fn clear_catalog_results(&mut self){
        self.catalog_query=None;self.catalog_rows.clear();self.catalog_has_next=false;self.catalog_offset=0;
    }
    fn begin_project_wizard(&mut self)->bool{
        if self.worker.is_some()||self.project_has_unsaved_work()||!self.burn_requests.is_empty()||self.close_prompt||self.exit_authorized||self.wizard.is_some(){return false;}
        // Settings belongs to the previous context. Never carry its pending
        // migration review into a new wizard or restore it after cancellation.
        self.settings_open=false;
        self.cancel_legacy_review();
        let mut draft=Self::default();
        draft.global_registry=self.global_registry.clone();
        draft.global_registry_attempted=self.global_registry_attempted;
        self.wizard=Some(Box::new(draft));self.wizard_step=0;self.wizard_rendered_step=None;self.wizard_previous_focus=None;self.wizard_cancel_pending=false;true
    }
    fn close_wizard_settings(&mut self,draft:&mut Studio){
        self.settings_open=false;
        draft.cancel_legacy_review();
        self.sync_wizard_registry(draft);
    }
    fn sync_wizard_registry(&mut self,draft:&Studio){
        self.global_registry=draft.global_registry.clone();
        self.global_registry_attempted=draft.global_registry_attempted;
    }
    fn wizard_project(&self)->anyhow::Result<disc_archive::project::Project>{
        if !self.can_create_managed(){anyhow::bail!("Finish browsing and apply or discard selection drafts first");}
        if self.sources.is_empty()&&self.media_connections.is_empty(){anyhow::bail!("Select at least one source");}
        if self.project_name.trim().is_empty(){anyhow::bail!("Enter a project name");}
        let project=self.snapshot()?;project.validate()?;Ok(project)
    }
    // Preserve a close request while settings or a draft worker owns the context.
    fn resolve_wizard_cancel(&mut self,draft:&mut Studio,requested:bool)->bool{
        self.wizard_cancel_pending|=requested;
        if !self.wizard_cancel_pending||self.settings_open||draft.worker.is_some(){return false;}
        draft.cancel_legacy_review();
        self.sync_wizard_registry(draft);
        self.wizard_rendered_step=None;
        self.wizard_previous_focus=None;
        self.wizard_cancel_pending=false;
        true
    }
    fn project_wizard_ui(&mut self,ctx:&egui::Context){
        let Some(mut draft)=self.wizard.take()else{return;};
        draft.poll();
        self.sync_wizard_registry(&draft);
        if self.wizard_saving{self.wizard=Some(draft);return;}
        // Resolve deferred cancellation before exposing another interactive frame.
        if self.resolve_wizard_cancel(&mut draft,false){return;}
        let mut open=true;let mut cancel=false;let mut finish=false;
        // Do not steal Escape from text editing, popups or Application Settings.
        // egui clears keyboard focus at the start of an Escape frame.
        // Retain the preceding frame's focus identity to avoid treating that
        // same key as a second, wizard-level cancellation action.
        let focus_released= self.wizard_previous_focus.is_some_and(|id|ctx.memory(|m|m.had_focus_last_frame(id)));
        if !self.settings_open&&draft.worker.is_none()&&!focus_released&&!ctx.wants_keyboard_input()&&!ctx.memory(|m|m.any_popup_open()){
            // A held Escape that already dismissed focus or a popup must
            // not become a new cancellation when the guard clears.
            cancel=ctx.input_mut(|i|{
                let mut fresh=false;
                i.events.retain(|event|{
                    let matched=matches!(event,egui::Event::Key{key:egui::Key::Escape,pressed:true,repeat:false,modifiers,..}
                        if modifiers.matches_logically(egui::Modifiers::NONE));
                    fresh|=matched;
                    !matched
                });
                fresh
            });
        }
        let titles=["Sources","Source options","Archive and disc options","Storage","Project name and save"];
        let mut step=self.wizard_step.min(titles.len()-1);
        let reset_scroll=wizard_scroll_reset(&mut self.wizard_rendered_step,step);
        egui::Window::new("New Project wizard").id(egui::Id::new("new_project_wizard")).open(&mut open).collapsible(false).resizable(true).default_width(760.).show(ctx,|ui|{
            ui.strong(format!("Step {} of {} — {}",step+1,titles.len(),titles[step]));
            ui.add_enabled_ui(draft.worker.is_none()&&!self.settings_open&&!self.wizard_cancel_pending,|ui|{
                let mut scroll=egui::ScrollArea::vertical().id_salt("wizard_step_content").max_height((ui.available_height()-70.).max(100.));
                if reset_scroll{scroll=scroll.vertical_scroll_offset(0.);}
                scroll.show(ui,|ui|{
                match step{
                    0=>{draft.source_selection_ui(ui,ctx);draft.unified_source_tree_ui(ui,ctx);},
                    1=>{
                        ui.checkbox(&mut draft.hash,"Calculate SHA-256 checksums");
                        ui.label("Include extensions (comma separated)");ui.text_edit_singleline(&mut draft.extensions);
                        ui.label("Exclude glob patterns (one per line)");ui.text_edit_multiline(&mut draft.exclusions);
                        for root in &draft.sources{
                            let mut checked=draft.refreshable_sources.contains(root);
                            if ui.checkbox(&mut checked,format!("Refresh {}",root.display())).changed(){
                                if checked{draft.refreshable_sources.push(root.clone());}else{draft.refreshable_sources.retain(|p|p!=root);}
                            }
                        }
                    },
                    2=>{
                        ui.label("Disc capacities (bytes, comma separated)");ui.text_edit_singleline(&mut draft.capacities);
                        ui.label("Reserve per disc (bytes)");ui.text_edit_singleline(&mut draft.reserve);
                        ui.label("Disc naming pattern");ui.text_edit_singleline(&mut draft.pattern);
                        egui::ComboBox::from_id_salt("wizard_strategy").selected_text(strategy_label(draft.strategy)).show_ui(ui,|ui|{
                            for strategy in [Strategy::Sequential,Strategy::Folder,Strategy::Maximum,Strategy::Hybrid]{ui.selectable_value(&mut draft.strategy,strategy,strategy_label(strategy));}
                        });
                    },
                    3=>draft.storage_ui(ui),
                    _=>{
                        ui.label(format!("{} local/network sources | {} media providers",draft.sources.len(),draft.media_connections.len()));
                        ui.label("Project name");ui.text_edit_singleline(&mut draft.project_name);
                        ui.weak("Creates a new saved managed project. No scan, image creation or recording starts automatically.");
                    }
                }
                });
                ui.separator();
                ui.horizontal_wrapped(|ui|{
                    // Render controls from the step that produced this
                    // frame, even when a navigation click changes next step.
                    let rendered_step=step;
                    if ui.add_enabled(rendered_step>0,egui::Button::new("Back")).clicked(){step=rendered_step-1;}
                    if rendered_step<titles.len()-1{
                        if ui.add_enabled(!draft.initial_source_drafts_pending(),primary_button(ui,"Next")).clicked(){step=rendered_step+1;}
                    }else if ui.add(primary_button(ui,"Create project")).clicked(){finish=true;}
                    if ui.button("Cancel").clicked(){cancel=true;}
                });
            });
            if draft.worker.is_some(){ui.spinner();ui.label(&draft.status);ctx.request_repaint_after(std::time::Duration::from_millis(100));}
            else if draft.status_error{ui.colored_label(ui.visuals().error_fg_color,&draft.status);}
        });
        if draft.settings_open{draft.settings_open=false;self.settings_open=true;}
        if self.resolve_wizard_cancel(&mut draft,cancel||!open){return;}
        if draft.worker.is_some(){self.wizard=Some(draft);return;}
        if self.settings_open{
            let mut settings_open=true;
            egui::Window::new("Application settings").id(egui::Id::new("application_settings_dialog")).open(&mut settings_open).resizable(true).default_width(740.).vscroll(true).show(ctx,|ui|{
                if self.wizard_cancel_pending{ui.label("Close Application settings to finish cancelling the new project.");}
                else{draft.global_services_ui(ui);}
            });
            if !settings_open{
                // A credential/settings worker belongs to the draft until
                // completion. Do not close or reload around pending work.
                if draft.worker.is_none(){
                    // Closing is not an explicit reload: preserve selection.
                    self.close_wizard_settings(&mut draft);
                }
            }
            self.sync_wizard_registry(&draft);
        }
        if self.resolve_wizard_cancel(&mut draft,false){return;}
        if finish&&!self.settings_open&&draft.worker.is_none(){
            match draft.wizard_project(){
                Ok(project)=>{
                    if let Some(path)=rfd::FileDialog::new().add_filter("Disc Archive project",&["das"]).set_file_name("archive.json.das").save_file(){
                        self.spawn_named(ctx,"Creating managed project",move||{
                            let path=disc_archive::project::normalized_save_path(&path)?;
                            disc_archive::project::create_managed_from_selection(&path,&project)?;
                            open_project_work(path)
                        });
                        self.sync_wizard_registry(&draft);
                        self.wizard_saving=true;self.wizard_step=step;self.wizard=Some(draft);
                        return;
                    }
                }
                Err(e)=>{draft.status=e.to_string();draft.status_error=true;}
            }
        }
        self.wizard_previous_focus=ctx.memory(|m|m.focused());
        self.wizard_step=step;self.wizard=Some(draft);
    }
    fn can_create_managed(&self)->bool{
        self.project_path.is_none()&&self.project_revision.is_none()&&self.history_link.is_none()&&self.journal_path.is_none()&&self.history_records.is_empty()&&self.jobs.is_empty()&&self.plan.is_none()&&self.inventory.is_none()&&self.manual_archive.is_empty()&&self.media_appended.is_empty()&&self.media_provenance.is_empty()&&self.media_relocations.is_empty()&&self.prepared_images.is_empty()&&self.burn_requests.is_empty()&&self.worker.is_none()&&!self.initial_source_drafts_pending()
    }
    fn create_managed_project_dialog(&mut self,ctx:&egui::Context){
        if !self.can_create_managed(){return;}
        match self.snapshot(){
            Ok(project)=>{
                if let Some(path)=rfd::FileDialog::new().add_filter("Disc Archive project",&["das"]).set_file_name("archive.json.das").save_file(){
                    self.stash_inline_tree();
                    self.spawn_named(ctx,"Creating managed project",move||{
                        let path=disc_archive::project::normalized_save_path(&path)?;
                        disc_archive::project::create_managed_from_selection(&path,&project)?;
                        open_project_work(path)
                    });
                }
            }
            Err(e)=>{self.status=format!("{e:#}");self.status_error=true;}
        }
    }
    fn project_has_unsaved_work(&self)->bool{
        self.dirty||self.initial_source_drafts_pending()
    }
    fn can_open_saved_project(&self)->bool{
        !self.project_has_unsaved_work()&&self.worker.is_none()&&self.plan.is_none()&&self.inventory.is_none()
    }
    fn open_saved_project_dialog(&mut self,ctx:&egui::Context){
        if !self.can_open_saved_project(){
            self.status="Finish pending work and apply or discard unsaved project selections before opening a project.".into();self.status_error=true;return;
        }
        if let Some(path)=rfd::FileDialog::new().add_filter("Disc Archive project",&["das","json"]).pick_file(){
            self.spawn(ctx,move||open_project_work(path));
        }
    }
    fn guard_project_save(&mut self)->bool{
        if self.initial_source_drafts_pending(){
            self.status="Apply or discard provider selection drafts in Library / sources before saving the project.".into();self.status_error=true;return false;
        }
        true
    }
    fn save_project_dialog(&mut self,ctx:&egui::Context){
        if !self.guard_project_save(){return;}
        match self.snapshot(){
            Ok(project)=>{
                let mut dialog=rfd::FileDialog::new().add_filter("Disc Archive project",&["das"]).set_file_name("archive.json.das");
                if let Some(parent)=self.project_path.as_ref().and_then(|p|p.parent()){dialog=dialog.set_directory(parent);}
                if let Some(path)=dialog.save_file(){
                    self.spawn(ctx,move||{let path=disc_archive::project::normalized_save_path(&path)?;let revision=disc_archive::project::save_new_revision(&path,&project)?;let catalog=planned_update(&path,&revision);Ok(Work::Saved(path,revision,catalog))});
                }
            }
            Err(e)=>{self.status=format!("{e:#}");self.status_error=true;}
        }
    }
    fn save_current_project(&mut self,ctx:&egui::Context){
        if !self.guard_project_save(){return;}
        let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone())else{
            self.save_project_dialog(ctx);return;
        };
        match self.snapshot().and_then(|p|{p.validate()?;Ok(p)}){
            Ok(project)=>{
                self.autosave_due=None;
                self.invalidate_burn_preview();
                self.spawn_named(ctx,"Saving project",move||{
                    Ok(match disc_archive::project::save_revision(&path,&revision,&project){
                        Ok(revision)=>{let catalog=planned_update(&path,&revision);Work::Saved(path,revision,catalog)},
                        Err(e)=>Work::SaveFailed(format!("Project not saved: {e:#}"))
                    })
                });
            }
            Err(e)=>{self.status=format!("Project not saved: {e:#}");self.status_error=true;}
        }
    }
    fn maybe_autosave(&mut self,ctx:&egui::Context){
        // Never start autosave during exit, a worker, or explicit close/review.
        if !self.dirty||self.initial_source_drafts_pending()||self.worker.is_some()||self.close_prompt||self.exit_authorized
            ||self.tab==5||self.autosave_blocked||self.project_revision.is_none()
            ||self.burn_confirm||self.verify_confirm||self.reconcile_confirm{
            self.autosave_due=None;return;
        }
        let now=std::time::Instant::now();
        // A press and release can span multiple frames with no input events.
        // Do not let an automatic save disable the controls mid-gesture.
        if ctx.input(|i|i.pointer.any_down()){
            self.autosave_due=Some(now+std::time::Duration::from_secs(1));
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
            return;
        }
        if self.autosave_due.is_none()||ctx.input(|i|!i.events.is_empty()){
            self.autosave_due=Some(now+std::time::Duration::from_secs(1));
        }
        let due=self.autosave_due.unwrap();
        if now<due{ctx.request_repaint_after(due-now);return;}
        // Incomplete form edits or a stale inventory stay dirty until valid.
        // Do not spam an error or launch a retry worker for invalid snapshots.
        if self.snapshot().and_then(|p|p.validate()).is_err(){return;}
        self.save_current_project(ctx);
    }
    fn spawn(&mut self,ctx:&egui::Context,f:impl FnOnce()->anyhow::Result<Work>+Send+'static){
        self.spawn_named(ctx,"Processing request",f);
    }
    fn spawn_named(&mut self,ctx:&egui::Context,name:&'static str,f:impl FnOnce()->anyhow::Result<Work>+Send+'static){
        if self.worker.is_some()||self.exit_authorized||self.close_prompt{return;}
        let (tx,rx)=mpsc::channel();let ctx=ctx.clone();
        let settings=self.storage.clone();
        let now=std::time::Instant::now();
        let activity=std::sync::Arc::new(std::sync::Mutex::new(disc_archive::progress::Snapshot::new(
            disc_archive::progress::Event{stage:name,done:0,total:None,unit:disc_archive::progress::Unit::Files},now)));
        self.activity=Some(activity.clone());self.activity_started=Some(now);
        self.pass_samples=Default::default();let samples=self.pass_samples.clone();
        std::thread::spawn(move||{
            let result=disc_archive::progress::scoped(move|event|{
                let now=std::time::Instant::now();
                if let Ok(mut meter)=activity.lock(){meter.observe(event,now);}
                if let Ok(mut passes)=samples.lock(){disc_archive::progress::record_pass(&mut passes,event,now);}
            },||disc_archive::storage::scoped(settings,f)).unwrap_or_else(|e|Work::Error(format!("{e:#}")));
            let _=tx.send(result);ctx.request_repaint();
        });
        self.worker=Some(rx);self.status_error=false;self.status=name.into();
    }
    fn start_confirmed_media_append(&mut self,ctx:&egui::Context){
        if let Some((path,proposal))=self.take_confirmed_media_proposal(){
            self.invalidate_burn_preview();
            self.spawn_media_review(ctx,"Apply reviewed media append",move||{
                let revision=disc_archive::media_append::apply_owned(&path,proposal)?;
                reload_committed_project(path,revision)
            });
        }
    }
    fn spawn_media_review(&mut self,ctx:&egui::Context,name:&'static str,f:impl FnOnce()->anyhow::Result<Work>+Send+'static){
        if self.worker.is_some()||self.exit_authorized||self.close_prompt{return;}
        let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.media_cancel=Some(flag.clone());
        self.spawn_named(ctx,name,move||disc_archive::progress::cancellable(flag,f));
    }
    fn poll_burn_progress(&mut self){
        if let Some(rx)=&self.burn_progress{for (id,stage,observed) in rx.try_iter(){
            if let disc_archive::optical::BurnStage::Activity(event)=stage{
                let passes=self.burn_passes.entry(id.clone()).or_default();
                if self.burn_meters.contains_key(&id){disc_archive::progress::record_pass(passes,event,observed);}
                else{disc_archive::progress::begin_pass(passes,event,observed);}
                self.burn_meters.entry(id.clone()).and_modify(|m|m.observe(event,observed)).or_insert_with(||disc_archive::progress::Snapshot::new(event,observed));
                self.burn_stages.insert(id,stage);continue;
            }
            if let disc_archive::optical::BurnStage::WritingProgress{written_sectors,total_sectors}=stage{
                if let Some((done,total))=written_sectors.checked_mul(2048).zip(total_sectors.checked_mul(2048))
                    .filter(|(done,total)|*total>0&&done<=total){
                    let e=disc_archive::progress::Event{stage:"Writing disc data",done,total:Some(total),unit:disc_archive::progress::Unit::Bytes};
                    let passes=self.burn_passes.entry(id.clone()).or_default();
                    if self.burn_meters.contains_key(&id){disc_archive::progress::record_pass(passes,e,observed);}
                    else{disc_archive::progress::begin_pass(passes,e,observed);}
                    self.burn_meters.entry(id.clone()).and_modify(|m|m.observe(e,observed)).or_insert_with(||disc_archive::progress::Snapshot::new(e,observed));
                }else{self.burn_meters.remove(&id);}
            }else{self.burn_meters.remove(&id);}
            self.burn_stages.insert(id,stage);
        }}
    }
    fn poll(&mut self){
        self.poll_burn_progress();
        let event=match self.worker.as_ref().map(|r|r.try_recv()){
            Some(Ok(v))=>Some(v),Some(Err(mpsc::TryRecvError::Disconnected))=>Some(Work::Error("Worker stopped unexpectedly".into())),_=>None};
        if let Some(event)=event{
            // The producer may have queued its final telemetry between the
            // first drain and delivery of the worker result. Drain again
            // before apply_work drops the receiver.
            self.poll_burn_progress();
            self.worker=None;self.activity=None;self.activity_started=None;self.media_cancel=None;self.burn_meters.clear();
            if self.wizard_saving{
                self.wizard_saving=false;
                if matches!(&event,Work::Project(..)){self.wizard=None;}
                else if let Some(draft)=self.wizard.as_mut(){draft.status=match &event{Work::Error(e)=>e.clone(),_=>"Project creation did not return a saved project".into()};draft.status_error=true;}
            }
            self.apply_work(event);
        }
    }
    fn apply_work(&mut self,event:Work){
            match event{
                Work::CreatedAndChecked(opened,checked)=>{
                    self.apply_work(*opened);
                    self.apply_work(*checked);
                }
                Work::MixedInventory(i)=>{self.replace_inventory(Some(i));self.inventory_stale=false;self.dirty=true;self.status="Mixed inventory reconstructed; existing plan and media entries retained".into();},
                Work::Inventory(i)=>{if !self.media_appended.is_empty(){self.status="Folder-only inventory replacement is blocked while explicit media additions exist. Use refresh or reopen the saved project.".into();self.status_error=true;}else{self.status=format!("Scanned {} files; {} exclusions; {} errors",i.files.len(),i.excluded.len(),i.errors.len());self.replace_inventory(Some(i));self.plan=None;self.comparison.clear();self.duplicate_groups.clear();self.inventory_stale=false;self.dirty=true;self.tab=0;}}
                Work::Plan(p)=>{self.status=format!("{} discs; {} unassigned files",p.discs.len(),p.oversized.len());self.selected=p.discs.first().map(|d|d.number);self.planner_folder=None;self.move_path.clear();self.reserve=p.reserve.to_string();self.strategy=p.strategy;self.plan=Some(p);self.comparison.clear();self.dirty=true;self.tab=1;}
                Work::Comparison(v)=>{self.comparison=v;self.status="Comparison complete".into();self.tab=2;}
                Work::Duplicates(v)=>{self.status=format!("{} duplicate groups",v.len());self.duplicate_groups=v;self.tab=4;}
                Work::Project(path,p,history,revision,catalog)=>{let appended=matches!(self.status.as_str(),"Saving reviewed plan additions"|"Apply reviewed media append");let version_applied=self.status=="Apply reviewed version change";let previous_discs=self.plan.as_ref().map_or(0,|plan|plan.discs.len());let mapping_repaired=matches!(self.status.as_str(),"Adopting project path mappings"|"Replacing unused provider endpoint");let endpoint_replaced=self.status=="Replacing unused provider endpoint";let preserve_browse=matches!(self.status.as_str(),"Creating managed project"|"Creating and checking selected sources")&&self.sources==p.sources&&self.source_selection==p.source_selection&&self.media_connections==p.media_connections&&self.media_http_trust==p.media_http_trust;self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;self.hold_filter.clear();self.readiness=None;self.diagnostic_file.clear();self.diagnostic_report=None;self.apply_planned_catalog(catalog);self.prepared_images=p.prepared_images;self.recorded_catalog=None;self.recorded_rows.clear();self.recorded_query=None;self.recorded_offset=0;self.recorded_next=false;self.project_revision=Some(revision);self.autosave_due=None;self.autosave_blocked=false;self.image_receipt=None;self.image_receipt_recovered=false;self.verify_receipt=None;self.image_path=None;self.manifest_path=None;self.history_link=p.recording_history;self.journal_path=None;self.jobs.clear();self.history_records.clear();self.history_error=None;self.burn_requests.clear();self.invalidate_burn_preview();match history{Ok(Some(snapshot))=>self.apply_history(snapshot),Ok(None)=>{},Err(e)=>self.history_error=Some(e)}self.project_path=Some(path);self.storage=p.storage;self.storage_report=None;self.planning_recorder=None;self.follow_media=false;self.auto_replan_media=false;self.media_checked=None;self.media_message.clear();self.project_name=p.name;self.sources=p.sources;self.refreshable_sources=p.refreshable_sources;self.subtree_refresh=p.subtree_refresh;self.source_selection=p.source_selection;self.folder_tree=None;self.folder_collapsed.clear();self.folder_visible.clear();self.manual_archive=p.manual_archive;self.media_connections=p.media_connections;self.library_inline_id=None;if !preserve_browse{self.picker_focus=None;self.inline_expanded.clear();self.inline_cache.clear();self.local_browser_roots.clear();self.local_browser_cache.clear();self.local_browser_open.clear();self.invalidate_local_picker();self.source_groups_collapsed.clear();}self.global_selected.clear();self.global_whole.clear();self.global_selection_dirty=false;self.media_http_trust=p.media_http_trust;self.reset_provider_membership();self.media_retry_seconds=p.media_retry_seconds;self.media_config_open=false;self.media_remove_confirm=false;self.media_scope_open=false;self.media_hierarchy=None;self.media_appended=p.media_appended;self.media_provenance=p.media_provenance;self.media_relocations=p.media_relocations;self.media_version_instance_reset();self.media_instance.clear();self.media_url.clear();self.media_mappings.clear();self.media_scope_all=true;self.media_scope_roots.clear();self.media_scope_ids.clear();self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.media_library=None;self.media_library_groups=Vec::new();self.media_library_collapsed.clear();self.media_unified_rows=Vec::new();self.media_library_page=0;self.media_preview.clear();self.media_http=false;self.media_delete=false;self.media_result=None;self.media_result_stale=false;self.media_result_status.clear();self.media_result_filter.clear();self.media_result_page=0;self.media_observation_id=None;self.media_unresolved.clear();self.media_history.clear();self.media_queue.clear();self.media_audit.clear();self.media_audit_page=0;self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;self.media_selected.clear();self.media_show_ack=false;self.media_change_page=0;self.media_match=None;self.media_proposal=None;self.media_apply_confirm=false;self.media_ack_confirm=false;self.manual_confirm=false;self.refresh_report=None;self.refresh_proposal=None;self.extensions=p.extensions.join(",");self.exclusions=p.exclusions.join("\n");self.hash=p.hash;self.capacities=p.capacities.iter().map(u64::to_string).collect::<Vec<_>>().join(",");self.reserve=p.reserve.to_string();self.strategy=p.strategy;self.pattern=p.naming_pattern;self.replace_inventory(p.inventory);self.plan=p.plan;self.selected=self.plan.as_ref().and_then(|p|p.discs.first()).map(|d|d.number);self.comparison.clear();self.duplicate_groups.clear();self.planner_folder=None;self.move_path.clear();self.tab=if matches!(self.status.as_str(),"Recording external archive declarations"|"Undoing external archive declaration"|"Adopting project path mappings"|"Replacing unused provider endpoint"){0}else if self.plan.is_some(){1}else{0};self.inventory_stale=false;self.dirty=false;self.status=if let Some(error)=&self.history_error{self.status_error=true;format!("Project opened; linked recording history unavailable: {error}")}else if endpoint_replaced{"Unused provider endpoint replaced; review the new selection and explicitly check sources. No credential transferred.".into()}else if mapping_repaired{"Project mappings updated; prior evidence retained. Explicitly check the new mapping before reviewing.".into()}else if appended{format!("Reviewed additions saved; {} new discs. Review assignments before preparing images.",self.plan.as_ref().map_or(0,|plan|plan.discs.len()).saturating_sub(previous_discs))}else if version_applied{"Reviewed version change saved; prior archive evidence retained.".into()}else{"Project opened".into()};}
                Work::Saved(path,revision,catalog)=>{self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;self.readiness=None;self.media_queue.clear();self.media_selected.clear();self.media_proposal=None;self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;self.media_apply_confirm=false;self.media_ack_confirm=false;self.media_http=false;self.media_delete=false;self.media_result_stale=true;self.refresh_report=None;self.refresh_proposal=None;self.apply_planned_catalog(catalog);self.status=format!("Project saved: {}",path.display());self.project_path=Some(path);self.project_revision=Some(revision);self.autosave_due=None;self.autosave_blocked=false;self.dirty=false;}
                Work::RefreshProposal(proposal)=>{self.status=format!("Reviewed additions: {} files, {} new discs; nothing saved",proposal.additions.len(),proposal.new_discs.len());self.refresh_proposal=Some(proposal);},
                Work::FolderTree(root,rows)=>{if self.sources.contains(&root){
                    self.folder_collapsed.clear();self.folder_visible=(0..rows.len()).collect();self.folder_tree=Some((root,rows));self.status="Folder policy browser loaded; no inventory changed".into();
                }}
                Work::ServiceProfile(mut c)=>{
                    if !self.guard_detailed_scope_transition(){return;}
                    self.stash_inline_tree();
                    // Import populates a draft only. It never overwrites a project or authorizes HTTP.
                    if let Some(prior)=self.media_connections.iter().find(|v|v.instance==c.instance&&v.service==c.service&&v.base_url==c.base_url){c.scope=prior.scope.clone();}
                    self.media_service=c.service;self.media_instance=c.instance;self.media_url=c.base_url;self.media_mappings=c.mappings.into_iter().map(|m|(m.remote_root,m.local_root.display().to_string())).collect();
                    self.load_scope_draft(&c.scope);
                    self.media_scope_open=false;self.media_library=None;self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();self.media_result=None;self.media_result_stale=true;self.media_observation_id=None;self.media_selected.clear();self.media_proposal=None;self.media_match=None;self.media_version_review=None;self.media_version_proposal=None;self.media_apply_confirm=false;self.media_version_confirm=false;self.media_http=false;self.media_delete=false;self.media_result_status.clear();
                    self.media_config_open=true;self.media_remove_confirm=false;
                    self.status="Service profile loaded as draft; existing matching project selection retained. Save connection explicitly.".into();
                }
                Work::SourceChildren(root,children)=>{self.local_browser_cache.insert(root.clone(),children);self.local_browser_open.insert(root);self.invalidate_local_picker();self.status="Source branch inspected; archive sources unchanged".into();},
                Work::InitialSourcesPrepared(revision,inventory,catalog,rows)=>{
                    self.replace_inventory(Some(inventory));self.inventory_stale=false;self.hash=true;self.dirty=false;
                    self.source_check=Some((revision.clone(),rows.clone()));
                    self.project_revision=Some(revision);self.autosave_due=None;self.autosave_blocked=false;
                    self.apply_planned_catalog(catalog);self.media_result_stale=true;self.media_queue.clear();self.media_selected.clear();
                    self.media_proposal=None;self.media_apply_confirm=false;self.media_match=None;self.media_version_instance_reset();self.readiness=None;
                    self.tab=0;
                    if rows.iter().all(SourceCheckRow::complete){self.status="All selected sources checked; review combined inventory before planning.".into();}
                    else{self.status_error=true;self.status="Local inventory saved; some provider checks need attention. See source results.".into();}
                }
                Work::PhysicalSourceSummary(revision,summary)=>{self.physical_summary=Some((revision,summary));self.status="Saved inventory attributed to resolved physical roots; no rescan performed.".into();}
                Work::SavedSourceSummary(revision,rows)=>{
                    self.source_check=Some((revision,rows));self.status="Saved source status loaded offline; no network check performed.".into();
                }
                Work::InitialMediaProposal(result)=>{
                    match result{
                        disc_archive::media_append::CombinedReview::Ready(proposal)=>{
                            self.combined_hold=None;self.select_saved_media(proposal.settings.clone());self.media_config_open=false;
                            self.media_result_stale=false;self.media_apply_confirm=false;self.media_proposal=Some(proposal);
                            self.tab=0;self.status="Initial mixed-source proposal ready; review assignments before applying.".into();
                        },
                        disc_archive::media_append::CombinedReview::Held(hold)=>{
                            self.status=format!("{} media candidates need review; archive plan unchanged",hold.rows.len());
                            self.combined_hold=Some(hold);self.hold_filter.clear();self.hold_selected.clear();self.hold_exclude=None;self.tab=0;
                        }
                    }
                }
                Work::SourceRefresh(report)=>{self.status=format!("Source refresh review: {} candidate additions; plan unchanged",report.count(disc_archive::refresh::Kind::New));self.refresh_report=Some(report);},
                Work::ReadyDiscs(result)=>{self.readiness=Some(result);self.status="Saved disc readiness refreshed; live checks still required".into();},
                Work::ProjectAssignment(request)=>{
                    if self.burn_requests.len()>=16||self.burn_requests.iter().any(|r|r.image==request.image){
                        self.status="Image already assigned or assignment limit reached".into();self.status_error=true;
                    }else{self.burn_requests.push(request);self.invalidate_burn_preview();self.status="Prepared disc assigned; select recorder and validate".into();}
                },
                Work::Diagnostic(report)=>{self.diagnostic_report=Some(report);self.status="Selected-file diagnostic complete; whole-disc status unchanged".into();},
                Work::PlannedResults(mut rows,term,offset)=>{self.planned_next=rows.len()>100;rows.truncate(100);self.planned_rows=rows;self.planned_query=Some(term);self.planned_offset=offset;self.status="Saved plan catalog search complete".into();},
                Work::RecordedResults(mut rows,term,offset)=>{self.recorded_next=rows.len()>100;rows.truncate(100);self.recorded_rows=rows;self.recorded_query=Some(term);self.recorded_offset=offset;self.status="Recording catalog search complete".into();},
                Work::SaveFailed(message)=>{self.status=message;self.status_error=true;self.autosave_due=None;self.autosave_blocked=true;},
                Work::Exported(message)=>self.status=message,
                Work::CatalogOpened(path,projects)=>{self.catalog_path=Some(path);self.catalog_projects=projects;self.catalog_rows.clear();self.catalog_project=None;self.catalog_offset=0;self.catalog_has_next=false;self.catalog_query=None;self.status="Catalog opened".into();self.tab=6;}
                Work::CatalogResults(mut rows,offset,term,project)=>{self.catalog_query=Some((term,project));self.catalog_has_next=rows.len()>100;rows.truncate(100);self.catalog_rows=rows;self.catalog_offset=offset;self.status=format!("Catalog page {}",offset/100+1);}
                Work::CatalogImported(id,projects)=>{self.catalog_projects=projects;self.catalog_rows.clear();self.catalog_query=None;self.catalog_has_next=false;self.catalog_offset=0;self.catalog_project=Some(id);self.status=format!("Imported planned snapshot {}",id);}
                Work::CatalogLinked=>{self.catalog_rows.clear();self.catalog_query=None;self.catalog_has_next=false;self.catalog_offset=0;self.status="Historical verification linked. Search to refresh.".into();}
                Work::ImageCreated(receipt,manifest,recovered)=>{self.readiness=None;if !self.prepared_images.iter().any(|p|p.to_string_lossy().eq_ignore_ascii_case(&receipt.output.to_string_lossy())){
                    self.prepared_images.push(receipt.output.clone());self.dirty=true;
                }
                self.status=if recovered{"Existing image reference recovered from historical metadata; current content not reverified".into()}else{format!("Image created; {} files verified; manifest and SHA-256 saved automatically",receipt.verified_files)};self.select_verification_image(Some(receipt.output.clone()));self.select_verification_manifest(Some(manifest));self.image_receipt_recovered=recovered;self.image_receipt=Some(receipt);}
                Work::ImageVerified(receipt)=>{self.status=format!("Image verified: {} files",receipt.files);self.verify_receipt=Some(receipt);}
                Work::ManifestSaved(path)=>{self.status=format!("Preparation manifest saved: {}",path.display());self.select_verification_manifest(Some(path));}
                Work::DetectedCapacity(d,bytes,plan)=>{self.drives=Some(d);self.capacities=bytes.to_string();self.dirty=true;self.comparison.clear();self.invalidate_burn_preview();self.verify_confirm=false;self.status=format!("Detected {} writable; review revised assignments",gb(bytes));if let Some(p)=plan{self.selected=p.discs.first().map(|d|d.number);self.planner_folder=None;self.move_path.clear();self.strategy=p.strategy;self.plan=Some(p);}}
                Work::MonitoredMedia(d,proposed)=>self.apply_monitored_media(d,proposed),
                Work::MonitorFailed(e)=>{self.drives=None;self.invalidate_burn_preview();self.verify_confirm=false;self.media_message=format!("Media inspection failed: {e}. Existing plan retained.");self.status=self.media_message.clone();self.status_error=true;}
                Work::Drives(d)=>{self.status=format!("{} recorders detected; {} discovery errors",d.recorders.len(),d.errors.len());self.drives=Some(d);}
                Work::Jobs(snapshot,message)=>{self.apply_history(snapshot);self.status_error=message.starts_with("Verification failed:")||message.starts_with("Quick structure check failed:");self.status=message;self.reconcile_confirm=false;self.verify_confirm=false;}
                Work::BatchPreview(v)=>{self.burn_previews=v;self.burn_confirm=false;self.status="Batch preview complete; inspect each target before authorizing".into();}
                Work::BatchDone(outcomes,snapshot)=>{self.burn_progress=None;self.burn_requests.clear();self.apply_history(snapshot);self.status=format!("Batch finished: {} written, {} errors; physical verification separate",outcomes.iter().filter(|o|o.receipt.is_some()).count(),outcomes.iter().filter(|o|o.error.is_some()).count());self.burn_outcomes=outcomes;}
                Work::MediaResult(_c,result)=>{
                    match result{
                        Ok(MediaActionResult::Message(message))=>{self.media_result_status=message.into();}
                        Ok(MediaActionResult::Library(v))=>{
                            let paths:Vec<_>=v.parents.iter().map(|p|p.path.clone()).collect();
                            match disc_archive::media::library_root_indices(&v.roots,&paths){
                                Ok(groups)=>{
                                    self.media_library_groups=vec![vec![];v.roots.len()+1];
                                    for (i,root) in groups.into_iter().enumerate(){self.media_library_groups[root.unwrap_or(v.roots.len())].push(i);}
                                    self.media_library_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();
                                    if self.media_hierarchy.is_some(){self.media_parent_collapsed.extend(v.parents.iter().map(|p|p.id));}
                                    self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_library=Some(v);self.rebuild_media_tree();self.media_library_page=0;self.media_scope_open=self.library_inline_id.is_none();
                                    self.media_result_status="Discovered library roots and items; select media".into();
                                }
                                Err(e)=>{self.media_library=None;self.media_result_status=format!("Library discovery grouping failed: {e}");self.status_error=true;}
                            }
                        }
                        Ok(MediaActionResult::Browse(trees,branch))=>{
                            let loaded=if let Some(id)=branch{merge_parent_branch(&mut self.media_parent_trees,id,trees).map(|_|{self.media_parent_collapsed.remove(&id);})}
                                else{self.media_parent_trees=trees;self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_collapsed.clear();Ok(())};
                            match loaded{
                                Ok(())=>{self.rebuild_media_tree();self.media_scope_open=self.library_inline_id.is_none();self.media_result_status="API browse complete; no observation or plan saved".into();}
                                Err(e)=>{self.media_result_status=format!("Branch not loaded: {e}");self.status_error=true;}
                            }
                        }
                        Ok(MediaActionResult::Version(v))=>{self.media_result_status=format!("Connected: {} {} (API {})",v.application,v.version,v.api);}
                        Ok(MediaActionResult::Snapshot(view,error))=>{
                            self.media_result_stale=view.stale;
                            self.media_result_status=if let Some(message)=error{self.status_error=true;message}
                                else if view.identity_changed{"Connection or mappings changed; previous inventory is not a matching baseline.".into()}
                                else if let Some(s)=&view.snapshot{format!("Saved review: {} {} (API {}), {} file records",s.review.version.application,s.review.version.version,s.review.version.api,s.review.files.len())}
                                else{"No saved inventory for this connection.".into()};
                            self.media_tree_rows=if view.stale||view.identity_changed{vec![]}else{view.snapshot.as_ref().map(|s|media_scope_rows(&s.review.files)).unwrap_or_default()};// A review snapshot replaces only the flat review tree.
                            // Keep the independent library expansion state intact.
                            self.media_tree_collapsed.clear();self.media_tree_visible=visible_media_rows(&self.media_tree_rows,&self.media_tree_collapsed);self.media_result=view.snapshot;self.media_result_page=0;self.media_observation_id=view.snapshot_id;self.media_unresolved=view.unresolved;self.media_history=view.historical;self.media_audit=view.audit;self.media_audit_page=0;self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;self.media_selected.clear();self.media_show_ack=false;self.media_change_page=0;self.media_match=None;self.media_proposal=None;self.media_apply_confirm=false;self.media_ack_confirm=false;
                        }
                        Ok(MediaActionResult::Match(report))=>{self.media_match=Some(report);self.media_result_status="Selected checksum review stored; no archive decision applied".into();}
                        Ok(MediaActionResult::MediaProposal(proposal))=>{self.media_proposal=Some(proposal);self.media_apply_confirm=false;self.media_result_status="Review proposed new disc assignment; no plan change yet".into();}
                        Ok(MediaActionResult::ScopeCompare(path,revision,scope,report))=>{
                            self.scope_comparison=Some((path,revision,_c,scope,report));
                            self.media_result_status="Read-only scope comparison completed; no observation or plan saved".into();
                        }
                        Ok(MediaActionResult::ProjectAudit(rows))=>{self.media_audit=rows;self.media_audit_page=0;self.media_result_status="Project-wide acknowledgement audit loaded".into();}
                        Ok(MediaActionResult::VersionProposal(proposal))=>{self.media_version_proposal=Some(proposal);self.media_version_confirm=false;self.media_result_status="Review version change before applying".into();}
                        Ok(MediaActionResult::VersionReview(report))=>{self.media_version_review=Some(report);self.media_result_status="Version evidence reviewed; prior archive remains unchanged".into();}
                        Err(message)=>{self.media_result_status=message;self.status_error=true;self.media_result_stale=true;self.media_match=None;self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;}
                    }
                    self.status=self.media_result_status.clone();
                },
                Work::Error(e)=>{self.status_error=true;self.burn_progress=None;self.burn_confirm=false;self.status=e;self.reconcile_confirm=false;self.verify_confirm=false;},
            }
    }
    fn snapshot(&self)->anyhow::Result<disc_archive::project::Project>{
        if self.inventory_stale{anyhow::bail!("Rescan changed sources before saving a project with inventory.");}
        self.snapshot_for_scan()
    }
    fn snapshot_for_scan(&self)->anyhow::Result<disc_archive::project::Project>{
        let (reserve,strategy)=self.plan.as_ref().map(|p|(p.reserve,p.strategy)).unwrap_or((self.reserve.trim().parse()?,self.strategy));
        Ok(disc_archive::project::Project{name:self.project_name.clone(),sources:self.sources.clone(),refreshable_sources:self.refreshable_sources.clone(),subtree_refresh:self.subtree_refresh.clone(),source_selection:self.source_selection.clone(),manual_archive:self.manual_archive.clone(),media_connections:self.media_connections.clone(),media_http_trust:self.media_http_trust.clone(),media_retry_seconds:self.media_retry_seconds,media_appended:self.media_appended.clone(),media_provenance:self.media_provenance.clone(),media_relocations:self.media_relocations.clone(),extensions:self.extensions.split(',').map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect(),exclusions:self.exclusions.lines().map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect(),hash:self.hash,capacities:caps(&self.capacities)?,reserve,strategy,naming_pattern:self.pattern.clone(),inventory:self.inventory.clone(),plan:self.plan.clone(),storage:self.storage.clone(),recording_history:self.history_link.clone(),prepared_images:self.prepared_images.clone(),..Default::default()})
    }
    fn begin_plan(&mut self,ctx:&egui::Context,compare:bool){
        let follow=if self.follow_media{self.planning_recorder.clone()}else{None};
        if self.follow_media&&(follow.is_none()||self.monitored_capacity().is_none()){self.status="Detect eligible inserted media first, or turn off Follow inserted media.".into();return;}
        let result=(||->anyhow::Result<_>{
            if self.inventory_stale{anyhow::bail!("Source settings changed; scan sources again before planning.");}
            let capacities=caps(&self.capacities)?;let reserve=self.reserve.trim().parse::<u64>()?;
            let i=self.inventory.as_ref().ok_or_else(||anyhow::anyhow!("Scan or load an inventory first"))?;
            if !i.errors.is_empty(){anyhow::bail!("Inventory has unresolved scan errors");}
            Ok((i.files.clone(),capacities,reserve))
        })();
        match result{
            Ok((files,capacities,reserve))=>{
                if self.plan.is_some()&&!compare{self.status="Use Replan or explicitly close the current plan first.".into();return;}
                let strategy=self.strategy;let marks=self.manual_archive.clone();
                self.spawn(ctx,move||{
                    let files=disc_archive::manual_archive::planning_files(&marks,&files)?;
                    if let Some(id)=follow{
                        let d=disc_archive::optical::discover()?;
                        let bytes=disc_archive::optical::planning_capacity(&d,&id,reserve)?;
                        return Ok(Work::DetectedCapacity(d,bytes,Some(plan_mixed(&files,&[bytes],reserve,strategy)?)));
                    }
                    if compare{Ok(Work::Comparison(editing::compare(&files,&capacities,reserve)?))}else{Ok(Work::Plan(plan_mixed(&files,&capacities,reserve,strategy)?))}
                });
            }
            Err(e)=>self.status=e.to_string(),
        }
    }
    fn catalog_search(&mut self,ctx:&egui::Context,offset:usize){
        let Some(path)=self.catalog_path.clone() else{return;};
        let term=self.catalog_term.clone();let project=self.catalog_project;
        self.clear_catalog_results();
        self.spawn(ctx,move||{let db=disc_archive::catalog::Catalog::open(&path,false)?;Ok(Work::CatalogResults(db.search(&term,project,101,offset)?,offset,term,project))});
    }
    // Navigation only: never apply a proposal, scan a provider or start
    // image/recording work simply because the next task is suggested.
    fn next_workspace(&self)->(usize,&'static str){
        if self.initial_source_drafts_pending(){return (0,"Review pending source selections");}
        if self.combined_hold.is_some(){return (0,"Resolve source review issues");}
        if let Some(tab)=self.media_proposal_workspace(){return (tab,if tab==0{"Review prepared initial archive"}else{"Review prepared media proposal"});}
        if let Some(plan)=&self.plan{
            if self.dirty||self.inventory_stale||!plan.oversized.is_empty()||plan.discs.is_empty(){return (1,"Review disc assignments");}
            if self.history_error.is_some(){return (9,"Review unavailable recording history");}
            let mut pending=0usize;let mut all_associated=true;
            // Borrow checked metadata instead of allocating a map of display strings on each Overview frame.
            let associated:std::collections::HashSet<usize>=match self.readiness.as_ref(){Some(Ok(list))=>list.discs.iter().filter(|d|d.request.is_some()).map(|d|d.number).collect(),_=>Default::default()};
            for d in &plan.discs{
                if d.files.is_empty(){continue;}
                if disc_archive::jobs::planned_status(d,plan.reserve,&self.history_records,false).pending(){
                    pending+=1;all_associated&=associated.contains(&d.number);
                }
            }
            if pending==0{return (9,"Review recording and verification evidence");}
            if all_associated{return (7,"Verify prepared image contents");}
            return (7,"Review image preparation");
        }
        if self.inventory_ready()&&self.media_connections.is_empty(){return (1,"Plan disc distribution");}
        if self.initial_review_ready(){return (0,"Review checked sources");}
        (0,"Select and check sources")
    }
    fn overview_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        workspace_heading(ui,"ARCHIVE WORKSPACE","Your archive workspace","Create a new optical archive or continue a saved project.");
        studio_card(ui,|ui|{
            ui.label(egui::RichText::new("CURRENT PROJECT").color(accent(ui)).small().strong());
            ui.label(egui::RichText::new(&self.project_name).size(26.0).strong());
            ui.label(self.project_path.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"No saved project revision".into()));
            if self.dirty{ui.colored_label(ui.visuals().warn_fg_color,"Unsaved project changes");}
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui|{
                let new_project=self.can_create_managed();
                if ui.add_enabled(new_project,egui::Button::new("Create managed project")).clicked(){self.create_managed_project_dialog(ctx);}
                let (next,label)=self.next_workspace();
                if ui.add_enabled(self.worker.is_none(),primary_button(ui,label).min_size(egui::vec2(180.0,40.0))).clicked(){self.tab=next;}
                if ui.add_enabled(self.can_open_saved_project(),egui::Button::new("Open saved project").min_size(egui::vec2(170.0,40.0))).clicked(){self.open_saved_project_dialog(ctx);}
                if ui.button("Save project").clicked(){self.save_current_project(ctx);}
                if ui.button("Save new project revision (Save As)").clicked(){self.save_project_dialog(ctx);}
            });
        });
        ui.collapsing("Recording history and evidence",|ui|studio_card(ui,|ui|self.archive_history_ui(ui)));
        ui.add_space(8.0);
        let metrics=[
            ("SOURCE PROVIDERS",(self.sources.len()+self.media_connections.len()).to_string()),
            ("INVENTORIED FILES",self.inventory.as_ref().map(|i|i.files.len().to_string()).unwrap_or_else(||"Not scanned".into())),
            ("PLANNED DISCS",self.plan.as_ref().map(|p|p.discs.len().to_string()).unwrap_or_else(||"Not planned".into())),
        ];
        let n=tile_columns(ui.available_width());
        for row in metrics.chunks(n){
            ui.columns(n,|cols|{
                for ((label,value),col) in row.iter().zip(cols.iter_mut()){
                    studio_card(col,|ui|{
                        ui.label(egui::RichText::new(*label).small().strong().weak());
                        ui.label(egui::RichText::new(value).size(22.0).strong());
                    });
                }
            });
        }
        ui.add_space(12.0);
        ui.collapsing("Guided archive setup (optional)",|ui|{
            ui.weak("Use these steps in order, or open any workspace directly. Navigation never scans, applies a plan, creates an image or records a disc.");
            let steps=[
                (14,"1. Configure services (optional)",if self.global_registry.as_ref().is_some_and(|r|!r.services.is_empty())||!self.media_connections.is_empty(){"Provider settings available"}else{"Optional for local-only archives"}),
                (0,"2. Choose sources and save project",if self.initial_source_drafts_pending(){"Review pending selections"}else if self.dirty{"Unsaved changes"}else if self.project_path.is_some(){"Project saved"}else{"Choose sources and save"}),
                (0,"3. Check sources and review inventory",if self.inventory_stale{"Inventory needs review"}else if self.inventory_ready()||self.initial_review_ready(){"Inventory information available"}else{"Check selected sources"}),
                (1,"4. Review disc assignments",if self.plan.is_some(){"Plan exists; review assignments"}else{"Plan not created"}),
                (7,"5. Prepare and verify images",if !self.prepared_images.is_empty(){"Image references available; verify contents"}else{"No registered images"}),
                (9,"6. Review recording and verification evidence",if self.history_error.is_some(){"History unavailable"}else if !self.history_records.is_empty(){"Historical evidence available"}else{"No recording attempts loaded"}),
            ];
            for (index,(tab,label,detail)) in steps.into_iter().enumerate(){
                ui.push_id(("guided_setup",index),|ui|ui.horizontal_wrapped(|ui|{
                    if ui.button(label).clicked(){if tab==14{self.settings_open=true;}else{self.tab=tab;}}
                    ui.weak(detail);
                }));
            }
            ui.weak("Image references and recording attempts are not proof of current verification.");
        });
        ui.heading("Archive workflow");
        let tiles=[
            (0,"01","Library and inventory","Select files, network shares and media services; scan and review together."),
            (1,"02","Plan disc distribution","Choose media capacity, compare strategies and adjust assignments."),
            (7,"03","Create and verify images","Generate UDF images and preparation manifests."),
            (10,"04","Burn discs","Experimental writing requires a journal and explicit authorization."),
            (9,"05","Verify and review jobs","Read back written discs and review persistent job history."),
            (6,"06","Search your archive","Browse planned and historically verified catalog entries."),
        ];
        for row in tiles.chunks(n){
            ui.columns(n,|cols|{
                for ((id,number,title,description),col) in row.iter().zip(cols.iter_mut()){
                    studio_card(col,|ui|{
                        ui.set_min_height(138.0);
                        ui.label(egui::RichText::new(*number).size(24.0).color(accent(ui)).strong());
                        ui.label(egui::RichText::new(*title).size(19.0).strong());
                        ui.label(*description);
                        ui.add_space(4.0);
                        if ui.push_id(*id,|ui|ui.add(primary_button(ui,"Open workspace"))).inner.clicked(){self.tab=*id;}
                    });
                }
            });
            ui.add_space(6.0);
        }
        studio_card(ui,|ui|{
            ui.colored_label(ui.visuals().warn_fg_color,"WINDOWS PREVIEW");
            ui.label("Single-recorder writing completed in owner testing; full physical readback acceptance remains pending. Use intended archive media only.");
        });
    }
    fn apply_planned_catalog(&mut self,catalog:PlannedUpdate){
        self.planned_catalog=Some(catalog);self.planned_rows.clear();self.planned_query=None;self.planned_offset=0;self.planned_next=false;
    }
    fn planned_search(&mut self,ctx:&egui::Context,offset:usize){
        let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        let term=self.planned_term.clone();
        self.planned_rows.clear();self.planned_query=None;self.planned_next=false;
        self.spawn_named(ctx,"Searching saved plan catalog",move||{
            let rows=disc_archive::catalog::search_planned(&path,&revision,&term,101,offset)?;
            Ok(Work::PlannedResults(rows,term,offset))
        });
    }
    fn planned_catalog_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.heading("Automatic planned-file catalog");
        ui.label("Saved plan assignments only; consult the recording catalog for actual write and verification evidence.");
        match &self.planned_catalog{
            Some(Ok(summary))=>{ui.label(summary.path.display().to_string());ui.label(format!("{} files | {} planned discs",summary.files,summary.discs));}
            Some(Err(e))=>{ui.colored_label(ui.visuals().warn_fg_color,format!("Plan catalog unavailable: {e}. Saved project retained."));}
            None=>{ui.label("Save or open a project to maintain its planned catalog automatically.");}
        }
        if self.project_path.is_none()||self.dirty{
            if self.dirty{ui.label("Unsaved changes: save the project before searching the current plan.");}
            return;
        }
        ui.horizontal_wrapped(|ui|{
            if editable_field(ui,&mut self.planned_term,""){self.planned_rows.clear();self.planned_query=None;self.planned_offset=0;self.planned_next=false;}
            if ui.button("Search planned files").clicked(){self.planned_search(ctx,0);}
            if ui.add_enabled(self.planned_offset>0,egui::Button::new("Previous planned files")).clicked(){self.planned_search(ctx,self.planned_offset.saturating_sub(100));}
            if ui.add_enabled(self.planned_next,egui::Button::new("Next planned files")).clicked(){self.planned_search(ctx,self.planned_offset.saturating_add(100));}
        });
        if self.planned_query.as_deref()!=Some(self.planned_term.as_str()){return;}
        if self.planned_rows.is_empty(){ui.label("No matching saved plan files.");}
        for f in &self.planned_rows{
            ui.group(|ui|{
                ui.strong(&f.archive);
                ui.label(format!("{} | {} bytes | not recording evidence",f.disc.as_deref().unwrap_or("Unassigned"),f.bytes));
                if let Some(hash)=&f.sha256{ui.collapsing("Planned checksum",|ui|{ui.label(hash);});}
            });
        }
    }
    fn recorded_search(&mut self,ctx:&egui::Context,offset:usize){
        let Some(link)=self.history_link.clone()else{return;};
        let term=self.recorded_term.clone();
        self.recorded_rows.clear();self.recorded_query=None;self.recorded_next=false;
        self.spawn_named(ctx,"Searching recorded archive",move||{
            let rows=disc_archive::catalog::search_recorded(&link,&term,101,offset)?;
            Ok(Work::RecordedResults(rows,term,offset))
        });
    }
    fn recorded_catalog_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.heading("Automatic project recording catalog");
        ui.label("Built from the original linked journal, including written discs with failed or missing readback. Historical evidence, not a current media integrity check.");
        match &self.recorded_catalog{
            Some(Ok(summary))=>{
                ui.label(summary.path.display().to_string());
                ui.label(format!("{} attempts | {} manifest file records | {} attempts missing manifests",summary.attempts,summary.files,summary.missing_manifests));
            }
            Some(Err(e))=>{ui.colored_label(ui.visuals().warn_fg_color,format!("Catalog refresh failed: {e}. Original journal retained."));}
            None=>{ui.label("Link or restore the original project journal to recover recording history.");}
        }
        if self.history_link.is_none()||self.history_error.is_some(){return;}
        ui.horizontal_wrapped(|ui|{
            if editable_field(ui,&mut self.recorded_term,""){
                self.recorded_rows.clear();self.recorded_query=None;self.recorded_offset=0;self.recorded_next=false;
            }
            if ui.button("Search recorded files").clicked(){self.recorded_search(ctx,0);}
            if ui.add_enabled(self.recorded_offset>0,egui::Button::new("Previous records")).clicked(){self.recorded_search(ctx,self.recorded_offset.saturating_sub(100));}
            if ui.add_enabled(self.recorded_next,egui::Button::new("Next records")).clicked(){self.recorded_search(ctx,self.recorded_offset.saturating_add(100));}
        });
        if self.recorded_query.as_deref()!=Some(self.recorded_term.as_str()){return;}
        if self.recorded_rows.is_empty(){ui.label("No matching recorded manifest files.");}
        for f in &self.recorded_rows{
            ui.group(|ui|{
                ui.strong(&f.archive);
                ui.label(format!("{} | attempt #{} | {} bytes",f.disc,f.attempt,f.bytes));
                ui.label(job_display_status(&f.write_state,f.verification.as_deref(),f.reconciled));
                ui.collapsing("Expected checksum",|ui|{ui.label(&f.sha256);});
            });
        }
    }
    fn catalog_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        use disc_archive::catalog::Catalog;
        ui.label(egui::RichText::new("06 / ARCHIVE CATALOG").small().weak().strong());
        ui.heading("Find files in your archive");
        ui.label("Search saved assignments without connecting the source drives. Planned does not mean burned or verified.");
        self.source_refresh_ui(ui,ctx,false);
        self.manual_archive_ui(ui,ctx);
        ui.separator();
        self.planned_catalog_ui(ui,ctx);
        ui.separator();
        self.recorded_catalog_ui(ui,ctx);
        ui.separator();
        ui.heading("Optional manual catalog / planned snapshots");
        ui.horizontal_wrapped(|ui|{
            if ui.button("Create catalog").clicked(){
                if let Some(path)=rfd::FileDialog::new().add_filter("Archive catalog",&["dac"]).set_file_name("archive.sqlite.dac").save_file(){
                    self.spawn(ctx,move||{let path=Kind::Catalog.normalize(&path)?;let db=Catalog::create(&path)?;let rows=db.projects()?;Ok(Work::CatalogOpened(path,rows))});
                }
            }
            if ui.button("Open catalog").clicked(){
                if let Some(path)=rfd::FileDialog::new().add_filter("Archive catalog",&["dac","sqlite","db"]).pick_file(){
                    self.spawn(ctx,move||{let db=Catalog::open(&path,false)?;let rows=db.projects()?;Ok(Work::CatalogOpened(path,rows))});
                }
            }
            if ui.add_enabled(self.catalog_path.is_some(),egui::Button::new("Close catalog")).clicked(){
                self.catalog_path=None;self.catalog_projects.clear();self.catalog_rows.clear();self.catalog_project=None;self.catalog_query=None;self.catalog_has_next=false;self.catalog_offset=0;
            }
        });
        let Some(path)=self.catalog_path.clone() else{ui.label("Create a local catalog or open an existing catalog to begin.");return;};
        ui.label(path.display().to_string());
        ui.strong(format!("{} saved project snapshots",self.catalog_projects.len()));
        ui.heading("2. Import a project snapshot");
        ui.horizontal_wrapped(|ui|{
            if ui.button("Import saved project").clicked(){
                if let Some(project)=rfd::FileDialog::new().add_filter("Disc Archive project",&["das","json"]).pick_file(){
                    let path=path.clone();
                    self.spawn(ctx,move||{let p=disc_archive::project::load(&project)?;let mut db=Catalog::open(&path,true)?;let id=db.import(&p)?;Ok(Work::CatalogImported(id,db.projects()?))});
                }
            }
            if ui.add_enabled(self.plan.is_some(),egui::Button::new("Import current plan snapshot")).clicked(){
                match self.snapshot(){
                    Ok(p)=>{let path=path.clone();self.spawn(ctx,move||{let mut db=Catalog::open(&path,true)?;let id=db.import(&p)?;Ok(Work::CatalogImported(id,db.projects()?))});}
                    Err(e)=>self.status=e.to_string(),
                }
            }
        });
        ui.label("Each import adds a separate planned snapshot. It does not replace previous imports.");
        ui.heading("3. Choose a project filter");
        let prior_project=self.catalog_project;
        let label=self.catalog_project.and_then(|id|self.catalog_projects.iter().find(|p|p.id==id)).map(|p|format!("{} (# {})",p.name,p.id)).unwrap_or_else(||"All projects".into());
        egui::ComboBox::from_label("Project filter").selected_text(label).show_ui(ui,|ui|{
            ui.selectable_value(&mut self.catalog_project,None,"All projects");
            for p in &self.catalog_projects{ui.selectable_value(&mut self.catalog_project,Some(p.id),format!("{} (# {}) - {} files, {} discs",p.name,p.id,p.files,p.discs));}
        });
        if prior_project!=self.catalog_project{self.clear_catalog_results();}
        ui.separator();
        ui.collapsing("Link historical verification evidence",|ui|{
        ui.label("Link historical readback evidence from the selected Burn journal attempt. This does not assert current media condition.");
        let target=self.catalog_project.zip(self.journal_path.clone()).zip(self.job_selection).and_then(|((project,journal),attempt)|{
            self.jobs.iter().find(|j|j.id==attempt).map(|j|(project,journal,attempt,j.disc_number))
        });
        if let Some((project,journal,attempt,disc))=target {
            ui.label(format!("Project #{} | disc #{} | attempt #{} | {}",project,disc,attempt,journal.display()));
            let verified=self.jobs.iter().find(|j|j.id==attempt).is_some_and(|j|j.verification_status.as_deref()==Some("content_verified")&&j.state=="written_unverified");
            if !verified{ui.label("Select an attempt with successful historical readback first.");}
            if ui.add_enabled(verified,egui::Button::new("Link selected attempt to selected project")).clicked(){
                let path=path.clone();
                self.spawn(ctx,move||{let mut db=Catalog::open(&path,true)?;db.link_verified(project,disc,&journal,attempt)?;Ok(Work::CatalogLinked)});
            }
        }else{ui.label("Select a project and open a burn journal with an attempt selected.");if ui.button("Open burn journal workspace").clicked(){self.tab=9;}}
        });
        ui.heading("4. Search catalog files");
        ui.horizontal_wrapped(|ui|{
            let response=ui.add(egui::TextEdit::singleline(&mut self.catalog_term).hint_text("Filename, archive path or SHA-256").desired_width(ui.available_width().min(380.)));
            editable_menu(ui,&response,&self.catalog_term);
            if response.changed(){self.clear_catalog_results();}
            if ui.button("Search").clicked()||(response.lost_focus()&&ui.input(|i|i.key_pressed(egui::Key::Enter))){self.catalog_search(ctx,0);}
        });
        let current=self.catalog_query.as_ref().map(|(term,project)|term==&self.catalog_term&&project==&self.catalog_project).unwrap_or(false);
        if !current{ui.label("Search to refresh results for the current filters.");return;}
        if self.catalog_rows.is_empty(){ui.label("No matching files. Try a different search or project filter.");}
        ui.horizontal_wrapped(|ui|{
            if ui.add_enabled(self.catalog_offset>0,egui::Button::new("Previous")).clicked(){self.catalog_search(ctx,self.catalog_offset.saturating_sub(100));}
            ui.label(format!("Page {} - {} results",self.catalog_offset/100+1,self.catalog_rows.len()));
            if ui.add_enabled(self.catalog_has_next,egui::Button::new("Next")).clicked(){self.catalog_search(ctx,self.catalog_offset.saturating_add(100));}
        });
        egui::ScrollArea::vertical().id_salt("catalog_results").max_height(480.).show(ui,|ui|{
            for f in &self.catalog_rows{
                ui.group(|ui|{
                    ui.strong(&f.archive);
                    ui.label(format!("{} (# {}) | {} | {} bytes",f.project,f.project_id,f.disc_label.as_deref().unwrap_or("Unassigned"),f.bytes));
                    ui.strong(catalog_status_label(&f.status));
                    if let Some(at)=&f.verified_at{ui.label(format!("Historical readback: {}",at));}
                    ui.push_id((f.project_id,&f.archive),|ui|ui.collapsing("Source and checksum",|ui|{ui.label(&f.source);ui.label(f.sha256.as_deref().unwrap_or("No recorded SHA-256"));}));
                });
            }
        });
    }
    fn burn_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        use disc_archive::{batch,optical};
        ui.label(egui::RichText::new("04 / BURN DISCS").small().weak().strong());
        ui.heading("Write your verified images");
        ui.horizontal_wrapped(|ui|{
            if ui.button("Prepare images").clicked(){self.burn_confirm=false;self.tab=7;}
            if ui.button("Verify / recover jobs").clicked(){self.burn_confirm=false;self.tab=9;}
        });
        ui.group(|ui|{
            ui.colored_label(ui.visuals().warn_fg_color,"Experimental physical writing - irreversible");
            ui.label("Use intended archive media only after reviewing the target. Physical verification acceptance is pending. Never retry automatically.");
        });
        ui.group(|ui|{
            ui.heading("1. Project recording history");
            if let Some(p)=&self.journal_path{ui.label(p.display().to_string());}
            else{ui.label("A persistent journal is required before writing.");}
            if ui.button(if self.journal_path.is_some(){"Review journal"}else{"Create or open journal"}).clicked(){
                self.burn_confirm=false;self.tab=9;
            }
        });
        ui.collapsing("Detailed recording history",|ui|self.archive_history_ui(ui));
        let mut assign_disc=None;
        let can_inspect=self.plan.is_some()&&self.project_path.is_some()&&self.project_revision.is_some()&&!self.dirty&&self.history_link.is_some()&&self.history_error.is_none();
        ui.heading("Project discs");
        let refresh=ui.add_enabled(can_inspect,egui::Button::new("Refresh disc readiness")).clicked();
        if can_inspect&&(refresh||self.readiness.is_none()){
            self.inspect_saved_images(ctx);return;
        }
        if !can_inspect{ui.label("Save the current plan and link its original journal to inspect readiness.");}
        else if let Some(result)=&self.readiness{
            match result{
                Ok(list)=>{
                    ui.label("Ready means matching saved metadata; live media and content checks remain mandatory.");
                    if list.unavailable_images>0{ui.colored_label(ui.visuals().warn_fg_color,format!("{} image references missing or incompatible; inspect advanced assignments or prepare/recover",list.unavailable_images));}
                    egui::ScrollArea::vertical().id_salt("burn_planned_discs").max_height(200.).show(ui,|ui|{
                        for d in &list.discs{
                            ui.push_id(d.number,|ui|ui.horizontal_wrapped(|ui|{
                                let assigned=d.request.as_ref().is_some_and(|r|self.burn_requests.iter().any(|a|a.image==r.image));
                                ui.label(format!("{} | {} files | {}",d.label,d.files,if assigned{"Assigned"}else{&d.status}));
                                if ui.add_enabled(d.request.is_some()&&!assigned&&self.burn_requests.len()<16,egui::Button::new("Assign disc")).clicked(){assign_disc=Some(d.number);}
                            }));
                        }
                    });
                }
                Err(e)=>{ui.colored_label(ui.visuals().error_fg_color,e);}
            }
        }
        if let Some(number)=assign_disc{
            let path=self.project_path.clone().unwrap();let revision=self.project_revision.clone().unwrap_or_default();
            self.spawn_named(ctx,"Resolving prepared project disc",move||{
                let (project,current)=disc_archive::project::load_revision(&path)?;
                if current!=revision{anyhow::bail!("Saved project changed; reopen before assigning discs");}
                Ok(Work::ProjectAssignment(batch::project_disc_request(&project,number)?))
            });return;
        }
        if self.history_link.is_some()&&(self.project_path.is_none()||self.dirty){ui.colored_label(ui.visuals().warn_fg_color,"Save a new project revision with its journal link before authorizing physical recording.");if ui.button("Save project").clicked(){self.save_current_project(ctx);return;}}
        ui.heading("2. Assign images to recorders");
        ui.label("Assign a prepared image to a recorder. Managed images supply the manifest and SHA-256 automatically; select the intended recorder before validation.");
        let mut selected_image=None;
        if !self.prepared_images.is_empty(){
            ui.collapsing("Prepared project images",|ui|{
                for (i,path) in self.prepared_images.iter().enumerate(){
                    ui.push_id(i,|ui|{
                        ui.label(path.display().to_string());
                        if ui.add_enabled(self.plan.is_some()&&self.burn_requests.len()<16&&self.history_error.is_none(),egui::Button::new("Assign prepared image")).clicked(){selected_image=Some(path.clone());}
                    });
                }
            });
        }
        if let Some(receipt)=&self.image_receipt{
            if ui.add_enabled(self.plan.is_some()&&self.burn_requests.len()<16&&self.history_error.is_none(),egui::Button::new(format!("Add last prepared image: {}",receipt.label))).clicked(){selected_image=Some(receipt.output.clone());}
        }
        if let (Some(image),Some(plan))=(selected_image,self.plan.as_ref()){
            match batch::managed_request(&image,plan){
                Ok(request)=>{
                    if self.burn_requests.iter().any(|r|r.image==request.image){
                        self.status="Image already assigned; review the existing assignment.".into();
                    }else{
                        self.burn_requests.push(request);
                        self.invalidate_burn_preview();
                        self.status="Prepared image assigned; choose its recorder.".into();
                    }
                }
                Err(e)=>{self.status=format!("{e:#}");self.status_error=true;}
            }
        }
        ui.strong(format!("{} recorder assignments",self.burn_requests.len()));
        ui.weak("Independent workers run concurrently after explicit batch authorization. Physical multi-drive acceptance is still pending.");
        if self.drives.is_none(){ui.label("Refresh recorders to see currently detected devices.");}
        let mut changed=false;
        ui.collapsing("Advanced manual / imported assignments",|ui|{
        if ui.button("Load explicit batch assignments (JSON)").clicked(){
            if let Some(path)=rfd::FileDialog::new().add_filter("Batch assignments",&["dab","json"]).pick_file(){
                self.burn_requests.clear();changed=true;
                match File::open(path).map_err(anyhow::Error::from).and_then(|f|serde_json::from_reader::<_,Vec<batch::Request>>(BufReader::new(f)).map_err(anyhow::Error::from)).and_then(|v|{batch::validate(&v,"WRITE-ONCE")?;Ok(v)}){
                    Ok(v)=>self.burn_requests=v,Err(e)=>self.status=format!("{e:#}"),
                }
            }
        }
        if ui.add_enabled(!self.burn_requests.is_empty(),egui::Button::new("Save batch assignments")).clicked(){
            if let Some(path)=rfd::FileDialog::new().add_filter("Batch assignments",&["dab"]).set_file_name("batch.json.dab").save_file(){
                let requests=self.burn_requests.clone();
                self.spawn_named(ctx,"Saving batch assignments",move||{
                    batch::validate(&requests,"WRITE-ONCE")?;
                    save_new(Kind::Batch.normalize(&path)?,&requests)?;
                    Ok(Work::Exported("Batch assignments saved; no recording authorized".into()))
                });return;
            }
        }
        if ui.add_enabled(self.burn_requests.len()<16,egui::Button::new("Add recorder assignment (parallel burn)")).clicked(){
            self.burn_requests.push(batch::Request{recorder:String::new(),image:PathBuf::new(),manifest:PathBuf::new(),sha256:String::new()});changed=true;
        }
        });
        if changed{self.invalidate_burn_preview();}
        if self.worker.is_some(){return;}
        if ui.button("Refresh recorders").clicked(){self.refresh_drive_snapshot(ctx);return;}
        let mut remove=None;
        let mut metadata_error=None;
        for (i,r) in self.burn_requests.iter_mut().enumerate(){
            ui.push_id(i,|ui|ui.group(|ui|{
                ui.heading(format!("Recorder assignment {}",i+1));
                let prior=r.recorder.clone();
                egui::ComboBox::from_label("Recorder").selected_text(if r.recorder.is_empty(){"Select recorder"}else{&r.recorder}).show_ui(ui,|ui|{
                    if let Some(d)=&self.drives{for rec in &d.recorders{
                        let state=match &rec.media{
                            Some(m) if m.blank_candidate()=>format!("{} blank, {} available",m.type_name(),gb(m.free_bytes().unwrap_or(0))),
                            Some(m)=>m.rejection().unwrap_or_else(||"Not eligible".into()),
                            None=>rec.inspection_error.clone().unwrap_or_else(||"No inspected media".into()),
                        };
                        ui.selectable_value(&mut r.recorder,rec.id.clone(),format!("{} {} {} | {}",rec.vendor,rec.product,rec.paths.join(", "),state));
                    }}
                });
                changed|=prior!=r.recorder;
                ui.label(if r.image.as_os_str().is_empty(){"No image selected".into()}else{r.image.file_name().unwrap_or(r.image.as_os_str()).to_string_lossy().into_owned()});
                egui::CollapsingHeader::new("Advanced image / manifest / checksum").default_open(r.image.as_os_str().is_empty()||r.manifest.as_os_str().is_empty()||r.sha256.is_empty()).show(ui,|ui|{
                if ui.button("Choose ISO").clicked(){if let Some(p)=rfd::FileDialog::new().add_filter("Image",&["iso"]).pick_file(){
                    // Changing the image invalidates any previous expected
                    // checksum and manifest. Managed images fill both fields.
                    r.image=p;r.manifest=PathBuf::new();r.sha256.clear();changed=true;
                    match disc_archive::image::load_managed_image(&r.image){
                        Ok(Some((receipt,manifest)))=>{r.image=receipt.output;r.manifest=manifest;r.sha256=receipt.sha256;}
                        Ok(None)=>{}
                        Err(e)=>metadata_error=Some(format!("Automatic image metadata unavailable: {e:#}. Select the correct manifest and checksum manually."))
                    }
                }}
                ui.label(if r.image.as_os_str().is_empty(){"No image selected".into()}else{r.image.display().to_string()});
                if ui.button("Choose manifest").clicked(){if let Some(p)=rfd::FileDialog::new().add_filter("Preparation manifest",&["dam","json"]).pick_file(){r.manifest=p;changed=true;}}
                ui.label(if r.manifest.as_os_str().is_empty(){"No manifest selected".into()}else{r.manifest.display().to_string()});
                ui.label("Expected SHA-256 (filled automatically for managed images)");
                let response=ui.add(egui::TextEdit::singleline(&mut r.sha256).hint_text("64 hexadecimal characters").desired_width(420.));editable_menu(ui,&response,&r.sha256);changed|=response.changed();
                });
                if ui.button("Remove assignment").clicked(){remove=Some(i);}
            }));
        }
        if let Some(i)=remove{self.burn_requests.remove(i);changed=true;}
        if changed{self.invalidate_burn_preview();}
        if let Some(error)=metadata_error{self.status=error;self.status_error=true;}
        ui.add_space(8.);
        ui.heading("3. Validate all assignments");
        ui.label("Managed image preview checks saved metadata and recorder capacity without rereading the ISO. Legacy images use full preview verification. Full writer checks still run before any physical write.");
        if ui.add_enabled(!self.burn_requests.is_empty()&&self.history_link.is_some()&&self.history_error.is_none(),egui::Button::new("Validate all assignments")).clicked(){
            self.burn_previews.clear();self.burn_confirm=false;
            let requests=self.burn_requests.clone();let link=self.history_link.clone().unwrap();let plan=self.plan.clone();
            self.spawn_named(ctx,"Validating recorder assignments",move||{
                batch::validate(&requests,"WRITE-ONCE")?;
                let history=link.open()?;
                let plan=plan.as_ref().ok_or_else(||anyhow::anyhow!("Project requires a disc plan"))?;
                let mut manifests=Vec::new();
                let mut previews=Vec::new();
                let mut paths=std::collections::HashSet::new();
                for r in requests{
                    let image=r.image.canonicalize()?;
                    if !paths.insert(image.to_string_lossy().to_lowercase()){anyhow::bail!("Duplicate image path");}
                    let manifest=serde_json::from_reader(BufReader::new(File::open(r.manifest)?))?;
                    disc_archive::image::check_planned_manifest(plan,&manifest)?;
                    history.check_overlap(&manifest)?;
                    for prior in &manifests{
                        if disc_archive::jobs::overlap(prior,&manifest).is_some()||prior.number==manifest.number||prior.label.eq_ignore_ascii_case(&manifest.label){anyhow::bail!("Duplicate disc or file across assignments");}
                    }
                    let p=optical::assignment_preview(&manifest,&image,&r.recorder,&r.sha256)?;
                    if !p.image_sha256.eq_ignore_ascii_case(&r.sha256){anyhow::bail!("Approved SHA-256 mismatch");}
                    previews.push(p);manifests.push(manifest);
                }
                Ok(Work::BatchPreview(previews))
            });return;
        }
        if self.burn_previews.is_empty(){ui.label("No current validated assignments.");}
        for p in &self.burn_previews{
            ui.group(|ui|{
                ui.strong("Read-only preview passed");
                ui.label(&p.recorder_id);
                if p.verified_files==0{
                    ui.label(format!("{} | saved image metadata matched; full image verification pending",p.media_type));
                }else{
                    ui.label(format!("{} | {} files verified in preview",p.media_type,p.verified_files));
                }
                ui.add(egui::ProgressBar::new(utilization(p.image_bytes as u128,p.free_bytes as u128)).text(format!("{} image / {} available",gb(p.image_bytes),gb(p.free_bytes))));
                ui.label(format!("SHA-256: {}",p.image_sha256));
            });
        }
        ui.heading("4. Authorize physical writing");
        ui.label("Preview is not permission to write. Select the confirmation below only after checking every target and the inserted media.");
        let ready=batch_preview_matches(&self.burn_requests,&self.burn_previews)&&self.journal_path.is_some()&&self.history_link.is_some()&&self.history_error.is_none()&&self.project_path.is_some()&&!self.dirty;
        if !ready {self.burn_confirm=false;}
        ui.add_enabled_ui(ready,|ui|{ui.checkbox(&mut self.burn_confirm,"I authorize irreversible writing to every listed recorder and confirm the intended blank media are inserted.");});
        if ui.add_enabled(ready&&self.burn_confirm,egui::Button::new("Confirm and start recording")).clicked(){
            let link=self.history_link.clone().unwrap();let requests=self.burn_requests.clone();
            let saved_path=self.project_path.clone().unwrap();
            let current=match self.snapshot(){Ok(p)=>p,Err(e)=>{self.status=format!("{e:#}");self.status_error=true;self.invalidate_burn_preview();return;}};
            self.burn_confirm=false;self.burn_previews.clear();self.burn_outcomes.clear();self.burn_stages.clear();self.burn_meters.clear();self.burn_passes.clear();
            let (tx,rx)=mpsc::channel();self.burn_progress=Some(rx);
            let repaint=ctx.clone();
            self.spawn_named(ctx,"Running authorized recording batch",move||{
                let saved=disc_archive::project::load(&saved_path)?;
                if serde_json::to_value(&saved)?!=serde_json::to_value(&current)?{anyhow::bail!("Saved project differs from current project; save and validate a new revision before recording");}
                let outcomes=batch::execute_project(requests,&saved,"WRITE-ONCE",|id,stage|{let _=tx.send((id.to_owned(),stage,std::time::Instant::now()));repaint.request_repaint();})?;
                Ok(Work::BatchDone(outcomes,history_update(link.snapshot()?)))
            });
        }
        if !self.burn_outcomes.is_empty(){
            ui.separator();ui.heading("Last batch results");
            for o in &self.burn_outcomes{
                ui.group(|ui|{
                    ui.strong(&o.recorder);
                    if let Some(e)=&o.error{ui.colored_label(ui.visuals().error_fg_color,"Failed or uncertain - inspect journal and media");ui.label(e);}
                    else if o.receipt.is_some(){ui.strong("Written, physical verification pending");}
                    else{ui.strong("No successful write receipt - inspect journal");}
                });
            }
            ui.collapsing("Recorder processing measurements",|ui|{
                for (id,passes) in &self.burn_passes{
                    ui.strong(id);
                    for p in passes.iter().filter(|p|p.event.total.is_some()){
                        ui.label(format!("{} | {} / {} {:?} | {}",p.event.stage,p.event.done,p.event.total.unwrap_or(0),p.event.unit,elapsed_text(p.elapsed)));
                    }
                }
            });
            if ui.button("Review journal and verify discs").clicked(){self.tab=9;self.burn_confirm=false;}
        }
    }
    fn jobs_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        use disc_archive::jobs::Journal;
        ui.label(egui::RichText::new("05 / VERIFY & RECOVER").small().weak().strong());
        ui.heading("Burn journal and disc verification");
        ui.horizontal_wrapped(|ui|{
            if ui.button("Disc planner").clicked(){self.tab=1;}
            if ui.button("Recording assignments").clicked(){self.verify_confirm=false;self.reconcile_confirm=false;self.burn_confirm=false;self.tab=10;}
        });
        ui.label("Persistent write attempts and historical readback results. This workspace never starts a burn.");
        ui.label("Keep the same journal for recovery; do not create a replacement to bypass unresolved attempts.");
        let mut open=None;
        if ui.add_enabled(self.history_link.is_none(),egui::Button::new("Create journal")).clicked(){if let Some(p)=rfd::FileDialog::new().add_filter("Burn journal",&["daj"]).set_file_name("jobs.sqlite.daj").save_file(){open=Some((p,true));}}
        if ui.add_enabled(self.history_link.is_none(),egui::Button::new("Open journal")).clicked(){if let Some(p)=rfd::FileDialog::new().add_filter("Burn journal",&["daj","sqlite","db"]).pick_file(){open=Some((p,false));}}
        if let Some((path,create))=open{
            self.burn_previews.clear();self.burn_confirm=false;self.journal_path=None;self.jobs.clear();self.job_selection=None;self.job_recorder.clear();self.reconcile_note.clear();self.reconcile_confirm=false;self.verify_confirm=false;
            self.spawn(ctx,move||{let path=if create{Kind::Journal.normalize(&path)?}else{path};let j=if create{Journal::create(&path)?}else{Journal::open(&path)?};Ok(Work::Jobs(history_update(j.snapshot(&path)?),"Journal linked to project; save project".into()))});return;
        }
        let Some(link)=self.history_link.clone() else{ui.label("Open or create a local journal to see recorded attempts.");return;};
        ui.label(link.path.display().to_string());
        if ui.button("Refresh linked job history").clicked(){self.spawn(ctx,move||Ok(Work::Jobs(history_update(link.snapshot()?),"Journal refreshed".into())));return;}
        if self.history_error.is_some(){ui.colored_label(ui.visuals().error_fg_color,"Restore the original linked journal and refresh before continuing.");return;}
        ui.heading("Recorded attempts");
        if self.jobs.is_empty(){ui.label("No burn attempts in this journal.");}
        let previous=self.job_selection;
        egui::ScrollArea::vertical().id_salt("job_history").max_height(260.).show_rows(ui,34.,self.jobs.len(),|ui,range|{
            for i in range{
                let j=&self.jobs[i];
                ui.selectable_value(&mut self.job_selection,Some(j.id),format!("#{} {} | {}",j.id,j.label,job_display_status(&j.state,j.verification_status.as_deref(),j.reconciliation.is_some())));
            }
        });
        if previous!=self.job_selection{self.diagnostic_file.clear();self.diagnostic_report=None;self.reconcile_confirm=false;self.verify_confirm=false;self.reconcile_note.clear();self.job_recorder.clear();}
        let Some(j)=self.jobs.iter().find(|j|Some(j.id)==self.job_selection) else{return;};
        let id=j.id;
        let unresolved=(j.state=="in_progress"||j.state=="outcome_unknown")&&j.reconciliation.is_none();
        let written=j.state=="written_unverified";
        ui.separator();
        ui.heading(format!("Attempt #{} - {}",id,j.label));
        ui.strong(job_display_status(&j.state,j.verification_status.as_deref(),j.reconciliation.is_some()));
        ui.label(format!("Recorder: {}",j.recorder));ui.label(format!("Image: {}",j.image));ui.label(format!("SHA-256: {}",j.sha256));
        ui.label(format!("Started: {} | Finished: {}",j.started,j.finished.as_deref().unwrap_or("not recorded")));
        ui.label(&j.detail);
        if let Some(q)=&j.quick_check{
            ui.label(format!("Latest quick structure check: {} | {} | {} (not full content verification)",if q.passed{"Passed"}else{"Failed"},q.recorder,q.at));
            ui.collapsing("Quick check detail",|ui|{ui.label(&q.detail);});
        }
        if let Some(note)=&j.reconciliation{ui.label(format!("Reconciliation: {} ({})",note,j.reconciled_at.as_deref().unwrap_or("unknown")));}
        if unresolved{
            ui.heading("Resolve interrupted attempt");
            ui.colored_label(ui.visuals().warn_fg_color,"Stop any orphaned writer and remove suspect media before reconciling. This does not assert a successful burn.");
            let response=ui.text_edit_multiline(&mut self.reconcile_note);editable_menu(ui,&response,&self.reconcile_note);
            ui.checkbox(&mut self.reconcile_confirm,"I confirmed the writer has stopped and suspect media was removed.");
            if ui.add_enabled(self.reconcile_confirm&&!self.reconcile_note.trim().is_empty(),egui::Button::new("Record reconciliation")).clicked(){
                let note=self.reconcile_note.clone();self.reconcile_confirm=false;
                self.spawn(ctx,move||{let j=link.open()?;j.reconcile(id,"INSPECTED-REMOVE-MEDIA",&note)?;Ok(Work::Jobs(history_update(j.snapshot(&link.path)?),"Reconciliation recorded".into()))});return;
            }
        }
        if written{
            ui.heading("Physical disc checks");
            ui.label("Choose quick structure check (names and sizes only), full readback (all file checksums), or targeted diagnostics. No check runs automatically after writing.");
            ui.label("Readback uses the stored manifest. Insert the intended disc and leave it inserted throughout verification. Results are historical, not proof of the currently inserted disc.");
            let prior=self.job_recorder.clone();
            egui::ComboBox::from_label("Readback recorder").selected_text(if self.job_recorder.is_empty(){"Select recorder"}else{&self.job_recorder}).show_ui(ui,|ui|{
                if let Some(d)=&self.drives{for r in &d.recorders{ui.selectable_value(&mut self.job_recorder,r.id.clone(),format!("{} {} {}",r.vendor,r.product,r.paths.join(", ")));}}
            });
            if prior!=self.job_recorder{self.verify_confirm=false;}
            if ui.button("Refresh recorder list").clicked(){self.refresh_drive_snapshot(ctx);return;}
            if let Some(d)=&self.drives{
                if d.recorders.is_empty(){ui.colored_label(ui.visuals().warn_fg_color,"No usable recorders detected. Physical checks are unavailable; existing recording history is unchanged.");}
                for e in &d.errors{ui.colored_label(ui.visuals().error_fg_color,format!("Discovery error: {e}"));}
                if !d.errors.is_empty()&&ui.button("Copy discovery errors").clicked(){ui.ctx().copy_text(d.errors.join("\n"));}
                if !d.errors.is_empty(){ui.label("If connected by Remote Desktop, compare discovery in a local console session or review the Windows removable storage remote-access policy. No policy is changed by this app.");}
            }
            let recorder_selected=self.drives.as_ref().is_some_and(|d|d.recorders.iter().any(|r|r.id==self.job_recorder));
            if !recorder_selected{self.verify_confirm=false;}
            ui.add_enabled_ui(recorder_selected,|ui|{ui.checkbox(&mut self.verify_confirm,"The intended disc is inserted in the selected recorder.");});
            ui.separator();
            if ui.add_enabled(self.verify_confirm&&recorder_selected,egui::Button::new("Quick structure check (no file hashing)")).clicked(){
                let recorder=self.job_recorder.clone();let link=link.clone();self.verify_confirm=false;
                self.spawn_named(ctx,"Checking disc structure",move||{
                    let j=link.open()?;
                    let message=match disc_archive::optical::check_logged_structure(&j,id,&recorder){
                        Ok(r)=>format!("Quick structure check passed: {} file names and sizes matched; content NOT verified; prior full-readback status unchanged",r.files),
                        Err(e)=>format!("Quick structure check failed: {e:#}; prior full-readback status unchanged"),
                    };
                    Ok(Work::Jobs(history_update(link.snapshot()?),message))
                });return;
            }
            ui.separator();
            ui.heading("Diagnose one file (read only)");
            ui.label("Compare the original source, recorded image and inserted disc against the journal manifest. This does not verify the whole disc or change recording status.");
            let files=self.history_records.iter().find(|r|r.job.id==id).and_then(|r|r.manifest.as_ref()).map(|m|&m.files);
            if let Some(files)=files{
                editable_field(ui,&mut self.diagnostic_file,"");
                ui.label("Enter the exact archive path, or select a matching file below.");
                let needle=self.diagnostic_file.to_lowercase();
                let mut chosen=None;
                egui::ScrollArea::vertical().id_salt("diagnostic_files").max_height(140.).show(ui,|ui|{
                    for f in files.iter().filter(|f|f.archive.to_lowercase().contains(&needle)).take(100){
                        if ui.selectable_label(self.diagnostic_file==f.archive,&f.archive).clicked(){chosen=Some(f.archive.clone());}
                    }
                });
                if let Some(path)=chosen{self.diagnostic_file=path;}
                let valid=files.iter().any(|f|f.archive==self.diagnostic_file);
                if ui.add_enabled(valid&&self.verify_confirm&&recorder_selected,egui::Button::new("Compare selected file")).clicked(){
                    let archive=self.diagnostic_file.clone();let recorder=self.job_recorder.clone();let link=link.clone();
                    self.verify_confirm=false;self.diagnostic_report=None;
                    self.spawn_named(ctx,"Diagnosing selected file",move||Ok(Work::Diagnostic(disc_archive::diagnostic::diagnose(&link,id,&archive,&recorder,"READ-SELECTED")?)));return;
                }
            }else{ui.label("No bound journal manifest available.");}
            if let Some(r)=&self.diagnostic_report{
                if r.attempt==id&&r.archive==self.diagnostic_file{
                    ui.group(|ui|{
                        ui.strong(&r.archive);
                        ui.label(format!("Expected: {} bytes | {}",r.expected_bytes,r.expected_sha256));
                        for (name,o) in [("Original source",&r.source),("Mounted ISO",&r.image),("Inserted disc",&r.physical)]{
                            ui.label(format!("{name}: {}",o.status.replace('_'," ")));
                            if let Some(n)=o.bytes{ui.label(format!("{n} bytes"));}
                            if let Some(h)=&o.sha256{ui.label(h);}
                            if let Some(d)=&o.detail{ui.collapsing("Diagnostic detail",|ui|{ui.label(d);});}
                        }
                        ui.label("Selected-file evidence only; same-label media require owner confirmation.");
                    });
                }
            }
            ui.separator();
            if ui.add_enabled(self.verify_confirm&&recorder_selected,egui::Button::new("Verify recorded disc (all files)")).clicked(){
                let recorder=self.job_recorder.clone();self.verify_confirm=false;
                self.spawn(ctx,move||{let j=link.open()?;let message=match disc_archive::optical::verify_logged_disc(&j,id,&recorder){Ok(r)=>format!("Verified {} files",r.files),Err(e)=>format!("Verification failed: {e:#}")};Ok(Work::Jobs(history_update(j.snapshot(&link.path)?),message))});
            }
        }
    }
    fn drives_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.label(egui::RichText::new("OPTICAL MEDIA / DEVICES").small().weak().strong());
        ui.heading("Optical drives and inserted media");
        ui.label("Read-only snapshot. Refresh after changing media. No writing or eject controls are available.");
        if ui.button("Open Disc planner / Follow inserted media").clicked(){self.tab=1;return;}
        if ui.button("Refresh recorders and media").clicked(){
            self.refresh_drive_snapshot(ctx);return;
        }
        let Some(d)=&self.drives else{ui.label("No current discovery result.");return;};
        ui.strong(format!("{} detected recorders",d.recorders.len()));
        for e in &d.errors{ui.colored_label(ui.visuals().error_fg_color,format!("Discovery error: {e}"));}
        if !d.errors.is_empty()&&ui.button("Copy discovery errors").clicked(){ui.ctx().copy_text(d.errors.join("\n"));}
        if d.recorders.is_empty(){ui.label("No usable recorders reported by IMAPI. This can indicate access or initialization errors rather than absent hardware.");}
        if !d.errors.is_empty(){ui.label("Remote Desktop can restrict direct device access. Compare with local console discovery and review Windows removable storage access policy. The app does not change these settings.");}
        for r in &d.recorders{
            ui.group(|ui|{
                ui.heading(format!("{} {} ({})",r.vendor,r.product,r.revision));
                ui.label(format!("Paths: {}",r.paths.join(", ")));
                ui.collapsing("Recorder identity and profiles",|ui|{ui.label(&r.id);ui.label(format!("{:?}",r.profiles));});
                if let Some(m)=&r.media{
                    ui.label(format!("{} (type {}) | status 0x{:04X}",m.type_name(),m.physical_type,m.status));
                    ui.label(format!("Physically blank: {} | Heuristically blank: {}",m.physically_blank,m.heuristically_blank));
                    ui.label(format!("Free sectors: {} / {}",m.free_sectors,m.total_sectors));
                    if let Some(bytes)=m.free_bytes(){ui.label(format!("Reported free: {}",gb(bytes)));}
                    if let Some(reason)=m.rejection(){ui.colored_label(ui.visuals().warn_fg_color,reason);}
                    else{ui.strong("Preliminary blank write-once candidate");}
                    if let Some(image)=&self.image_receipt{
                        ui.label(format!("Last created image {}: {}",image.label,if m.fits_image(image.bytes){"fits reported capacity (not authorization to burn)"}else{"not eligible or insufficient capacity"}));
                    }
                }
                if let Some(e)=&r.inspection_error{ui.label(format!("Media inspection: {e}"));}
            });
        }
    }
    fn managed_image_target(&self,number:usize)->Option<(PathBuf,String,usize)>{
        if self.dirty||self.inventory_stale||self.worker.is_some()||self.close_prompt||self.exit_authorized{return None;}
        let plan=self.plan.as_ref()?;
        let disc=plan.discs.iter().find(|d|d.number==number)?;
        if disc.files.is_empty()||!disc_archive::jobs::planned_status(disc,plan.reserve,&self.history_records,self.history_error.is_some()).pending(){return None;}
        Some((self.project_path.clone()?,self.project_revision.clone()?,number))
    }
    // A receipt describes a completed check of a particular pair, not an
    // assurance that either file remains unchanged. Re-selecting either input
    // explicitly invalidates the displayed independent verification receipt.
    fn select_verification_image(&mut self,path:Option<PathBuf>){
        self.image_path=path;self.verify_receipt=None;
    }
    fn select_verification_manifest(&mut self,path:Option<PathBuf>){
        self.manifest_path=path;self.verify_receipt=None;
    }
    fn verification_target(&self)->Option<(PathBuf,PathBuf)>{
        if self.worker.is_some()||self.close_prompt||self.exit_authorized{return None;}
        Some((self.manifest_path.clone()?,self.image_path.clone()?))
    }
    fn start_image_verification(&mut self,ctx:&egui::Context)->bool{
        let Some((manifest,image))=self.verification_target()else{return false;};
        self.verify_receipt=None;
        self.spawn_named(ctx,"Verifying image",move||{
            let p:disc_archive::image::PreparedDisc=serde_json::from_reader(BufReader::new(File::open(manifest)?))?;
            Ok(Work::ImageVerified(disc_archive::image::verify_udf(&p,&image)?))
        });
        true
    }
    fn image_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.label(egui::RichText::new("03 / CREATE IMAGES").small().weak().strong());
        ui.heading("Prepare verified disc images");
        ui.label("Create UDF 2.01 images and verify their contents. No physical media is written.");
        ui.label(format!("{} prepared image references retained in this project",self.prepared_images.len()));
        self.image_association_ui(ui,ctx);
        let associations=checked_image_associations(self.dirty,self.readiness.as_ref());
        ui.horizontal_wrapped(|ui|{
            if ui.button("Disc planner").clicked(){self.tab=1;}
            if ui.button("Recording history").clicked(){self.tab=9;}
        });
        ui.heading("1. Choose a planned disc");
        ui.collapsing("Storage locations and requirements",|ui|{
        ui.label("Use a local NTFS image destination. Storage preflight checks staging, IMAPI stash and final image space.");
        ui.label(format!("Scratch: {}",self.storage.scratch.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"Image destination for staging; system temp for helpers".into())));
        let managed_location=self.project_path.as_ref().map(|path|disc_archive::image::project_image_directory(path,&self.storage));
        match managed_location{
            Some(Ok(dir))=>{ui.label(format!("Project image folder: {}",dir.display()));}
            Some(Err(e))=>{ui.colored_label(ui.visuals().warn_fg_color,format!("Project image folder unavailable: {e:#}"));}
            None=>{ui.label("Save a project for automatic image storage; unsaved work can still choose an individual file.");}
        }
        if ui.button("Storage settings").clicked(){self.tab=12;}
        });
        // Managed preparation uses only the saved path/revision/disc; the
        // worker reloads and validates that revision. No in-memory plan clone.
        let mut managed=None;
        let mut chosen=None;
        if let Some(p)=self.plan.as_ref(){
            let statuses:std::collections::BTreeMap<_,_>=p.discs.iter().map(|d|(d.number,disc_archive::jobs::planned_status(d,p.reserve,&self.history_records,self.history_error.is_some()))).collect();
            if !p.discs.iter().any(|d|d.number==self.image_disc){self.image_disc=p.discs.iter().find(|d|!d.files.is_empty()&&statuses[&d.number].pending()).or_else(||p.discs.first()).map(|d|d.number).unwrap_or(0);}
            egui::ComboBox::from_label("Disc to prepare").selected_text(format!("Disc {}",self.image_disc)).show_ui(ui,|ui|{
                for d in &p.discs{let image=associations.get(&d.number).map(|(label,_)|label.as_str()).unwrap_or("association not checked");ui.selectable_value(&mut self.image_disc,d.number,format!("{} - {} files - {} | {}",d.label,d.files.len(),statuses[&d.number].label(),image));}
            });
            if let Some(d)=p.discs.iter().find(|d|d.number==self.image_disc){
                ui.strong(format!("{} | {} files",d.label,d.files.len()));
                ui.add(egui::ProgressBar::new(utilization(d.estimated_used as u128,d.capacity.saturating_sub(p.reserve) as u128)).text(format!("{} estimated / {} usable",gb(d.estimated_used),gb(d.capacity.saturating_sub(p.reserve)))));
                ui.heading("2. Prepare manifest or create image");
                ui.label("Create verified image automatically saves its exact preparation manifest and image SHA-256 beside the ISO. Separate manifest export is optional.");
                let mut prepare=false;let mut manual=false;
                let state=statuses[&d.number];
                if !state.pending(){ui.colored_label(ui.visuals().warn_fg_color,format!("{}; review project disc history before preparing another image.",state.label()));}
                let can_create=!d.files.is_empty()&&state.pending();
                let create=ui.add_enabled(self.managed_image_target(d.number).is_some(),primary_button(ui,"Prepare / recover project image")).clicked();
                ui.collapsing("Manual image destination and manifest export",|ui|{
                    prepare=ui.add_enabled(can_create,egui::Button::new("Save preparation manifest")).clicked();
                    manual=ui.add_enabled(can_create,egui::Button::new("Create image as...")).clicked();
                });
                if self.project_path.is_some()&&(self.dirty||self.inventory_stale||self.project_revision.is_none()){ui.label("Save current project changes and resolve stale inventory before managed image preparation.");}
                if create{managed=self.managed_image_target(d.number);}
                else if prepare||manual{chosen=Some((p.clone(),d.number,d.label.clone(),manual));}
            }
        }else{ui.label("Open or create a disc plan to generate an image.");if ui.button("Go to disc planner").clicked(){self.tab=1;}}
        if let Some((path,revision,n))=managed{
            self.image_receipt=None;self.verify_receipt=None;
            self.spawn_named(ctx,"Preparing project image",move||{
                let (receipt,manifest,recovered)=disc_archive::image::prepare_project_image(&path,&revision,n)?;
                Ok(Work::ImageCreated(receipt,manifest,recovered))
            });
        }else if let Some((p,n,label,manual))=chosen{
            if manual{
                let mut dialog=rfd::FileDialog::new().add_filter("UDF image",&["iso"]).set_file_name(format!("{label}.iso"));
                if let Some(dir)=&self.storage.image_output{dialog=dialog.set_directory(dir);}
                if let Some(path)=dialog.save_file(){
                    self.image_receipt=None;self.verify_receipt=None;
                    self.spawn_named(ctx,"Preparing image",move||{let (receipt,manifest)=disc_archive::image::create_udf_managed(&p,n,&path)?;Ok(Work::ImageCreated(receipt,manifest,false))});
                }
            }else if let Some(path)=rfd::FileDialog::new().add_filter("Preparation manifest",&["dam"]).set_file_name(format!("{label}.json.dam")).save_file(){
                self.spawn_named(ctx,"Preparing manifest",move||{let path=Kind::Manifest.normalize(&path)?;let manifest=disc_archive::image::prepare(&p,n)?;save_new(path.clone(),&manifest)?;Ok(Work::ManifestSaved(path))});
            }
        }
        ui.separator();
        ui.heading("3. Verify an existing image independently");
        ui.label("Check the exact image against its preparation manifest. Preparing or recovering an image selects the pair; verification is a separate explicit action.");
        if self.image_receipt.is_some()&&self.image_receipt_recovered{ui.colored_label(ui.visuals().warn_fg_color,"Recovery itself did not reverify image content. Use the independent check for current evidence.");}
        ui.horizontal_wrapped(|ui|{
            if ui.button("Choose manifest").clicked(){if let Some(path)=rfd::FileDialog::new().add_filter("Preparation manifest",&["dam","json"]).pick_file(){self.select_verification_manifest(Some(path));}}
            ui.label(self.manifest_path.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"No manifest selected".into()));
        });
        ui.horizontal_wrapped(|ui|{
            if ui.button("Choose image").clicked(){if let Some(path)=rfd::FileDialog::new().add_filter("UDF image",&["iso"]).pick_file(){self.select_verification_image(Some(path));}}
            ui.label(self.image_path.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"No image selected".into()));
        });
        ui.horizontal_wrapped(|ui|{
            if ui.add_enabled(self.verification_target().is_some(),primary_button(ui,"Verify image against manifest")).clicked(){self.start_image_verification(ctx);}
            if ui.add_enabled(self.worker.is_none()&&(self.image_path.is_some()||self.manifest_path.is_some()),egui::Button::new("Clear verification selection")).clicked(){
                self.select_verification_image(None);self.select_verification_manifest(None);
            }
        });
        if let Some(r)=&self.image_receipt{
            ui.separator();ui.heading(if self.image_receipt_recovered{"Recovered historical creation receipt"}else{"Last image creation receipt"});
            ui.label(r.output.display().to_string());ui.label(format!("{} | {} bytes | {} files verified at creation",r.label,r.bytes,r.verified_files));
            ui.label(format!("SHA-256: {}",r.sha256));
        }
        if let Some(r)=&self.verify_receipt{
            ui.separator();ui.heading("Last successful independent image verification");
            ui.weak("Result for the selected pair at the time of the check; not ongoing verification.");
            ui.label(format!("{} files | {} payload bytes | {} image bytes",r.files,r.payload_bytes,r.image_bytes));
            ui.label(format!("SHA-256: {}",r.sha256));
        }
        ui.label("An image receipt or successful image check is not a burned or physically verified disc.");
        if self.image_receipt.is_some()||self.verify_receipt.is_some(){
            ui.collapsing("Optional physical recording workflow",|ui|{
                ui.weak("Separate explicit assignment, preview and authorization are required.");
                ui.horizontal_wrapped(|ui|{
                    if ui.button("Inspect optical drives").clicked(){self.tab=8;}
                    if ui.button("Review burn assignments").clicked(){self.burn_confirm=false;self.tab=10;}
                });
            });
        }
    }
    fn sources_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        workspace_heading(ui,"01 / LIBRARY","Select your archive sources","Choose local files, network folders and configured media services. Originals are never modified.");
        // Keep both panes wide enough for nested trees and result controls.
        if ui.available_width()>=1200.0 {
            ui.columns(2,|cols|{
                studio_card(&mut cols[0],|ui|self.library_source_picker_ui(ui,ctx));
                studio_card(&mut cols[1],|ui|self.source_results_ui(ui,ctx));
            });
        }else{
            studio_card(ui,|ui|self.library_source_picker_ui(ui,ctx));
            studio_card(ui,|ui|self.source_results_ui(ui,ctx));
        }
    }
    fn library_source_picker_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.heading("Source tree");
        ui.weak("Local paths, network shares and Services share this project selection. Expand only the branches you need.");
        self.source_selection_ui(ui,ctx);
        self.unified_source_tree_ui(ui,ctx);
        self.source_options_ui(ui,ctx);
    }
    fn saved_revision_change_allowed(&self)->bool{
        !self.project_has_unsaved_work()&&self.worker.is_none()&&self.burn_requests.is_empty()
            &&self.project_path.is_some()&&self.project_revision.is_some()&&!self.exit_authorized&&!self.close_prompt
    }
    fn source_refresh_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context,settings:bool){
        use disc_archive::refresh::Kind;
        ui.collapsing("Source refresh / check for new files",|ui|{
            ui.label("Static sources are not walked during refresh. Select the sources that may grow. Check for new files, review a plan delta, then explicitly apply.");
            if settings{
                let mut browse_folder=None;
                for root in &self.sources{
                    let mut enabled=self.refreshable_sources.contains(root);
                    if ui.checkbox(&mut enabled,format!("Refresh {}",root.display())).changed(){
                        if enabled{self.refreshable_sources.push(root.clone());}else{self.refreshable_sources.retain(|p|p!=root);}
                        self.dirty=true;self.refresh_report=None;self.refresh_proposal=None;
                    }
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new(format!("Browse subfolders of {}",root.display()))).clicked(){browse_folder=Some(root.clone());}
                }
                if let Some(root)=browse_folder{
                    self.folder_tree=None;self.folder_visible.clear();
                    self.spawn_media_review(ctx,"Browsing source folders",move||{
                        let rows=disc_archive::refresh::browse_subfolders(&root)?;
                        Ok(Work::FolderTree(root,rows))
                    });
                }
                if let Some((root,rows))=&self.folder_tree{
                    let mut open=true;let mut done=false;let mut toggle=None;let mut change=None;
                    egui::Window::new("Folder refresh policies").id(egui::Id::new("folder_refresh_tree")).open(&mut open).default_size([720.,520.]).resizable(true).show(ctx,|ui|{
                        ui.label(root.display().to_string());
                        ui.label("Checked folders refresh; unchecked folders are static. Descendants inherit unless overridden.");
                        let default=self.refreshable_sources.contains(root);
                        egui::ScrollArea::vertical().max_height(420.).show_rows(ui,26.,self.folder_visible.len(),|ui,range|{
                            for i in range{
                                let row=self.folder_visible[i];let path=&rows[row];
                                let mut enabled=disc_archive::refresh::folder_refresh_state(root,path,default,&self.subtree_refresh);
                                let explicit=self.subtree_refresh.iter().any(|r|r.source==*root&&r.relative==*path);
                                ui.push_id(("folder_policy",row),|ui|{ui.horizontal(|ui|{
                                    ui.add_space((path.components().count().saturating_sub(1).min(24)*16) as f32);
                                    if ui.small_button(if self.folder_collapsed.contains(path){">"}else{"v"}).clicked(){toggle=Some(path.clone());}
                                    let name=path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                                    let response=ui.checkbox(&mut enabled,format!("{name} {}",if explicit{"(override)"}else{"(inherited)"}));
                                    if response.changed(){change=Some((path.clone(),Some(enabled)));}
                                    response.context_menu(|ui|{
                                        if ui.button("Copy folder path").clicked(){ui.ctx().copy_text(root.join(path).display().to_string());ui.close_menu();}
                                        if explicit&&ui.button("Remove override (inherit)").clicked(){change=Some((path.clone(),None));ui.close_menu();}
                                    });
                                    if explicit&&ui.small_button("Inherit").clicked(){change=Some((path.clone(),None));}
                                });});
                            }
                        });
                        ui.label(format!("{} directories",rows.len()));
                        if ui.button("Done").clicked(){done=true;}
                    });
                    if let Some(path)=toggle{
                        if !self.folder_collapsed.remove(&path){self.folder_collapsed.insert(path);}
                        self.folder_visible=rows.iter().enumerate().filter(|(_,p)|!p.ancestors().skip(1).any(|a|self.folder_collapsed.contains(a))).map(|(i,_)|i).collect();
                    }
                    if let Some((relative,value))=change{
                        self.subtree_refresh.retain(|r|r.source!=*root||r.relative!=relative);
                        if let Some(refresh)=value{self.subtree_refresh.push(disc_archive::refresh::SubtreePolicy{source:root.clone(),relative,refresh});}
                        self.dirty=true;self.refresh_report=None;self.refresh_proposal=None;
                    }
                    if !open||done{self.folder_tree=None;self.folder_visible.clear();}
                }
                let mut remove=None;
                for (i,rule) in self.subtree_refresh.iter_mut().enumerate(){
                    ui.push_id(("subtree_policy",i),|ui|{ui.horizontal_wrapped(|ui|{
                        ui.label(rule.source.join(&rule.relative).display().to_string());
                        if ui.checkbox(&mut rule.refresh,"Refresh (unchecked = static)").changed(){self.dirty=true;self.refresh_report=None;self.refresh_proposal=None;}
                        if ui.button("Inherit").clicked(){remove=Some(i);}
                    });});
                }
                if let Some(i)=remove{self.subtree_refresh.remove(i);self.dirty=true;self.refresh_report=None;self.refresh_proposal=None;}
            }
            ui.label(format!("{} refreshable / {} total sources; {} subtree overrides",self.refreshable_sources.len(),self.sources.len(),self.subtree_refresh.len()));
            let can=self.saved_revision_change_allowed()&&self.inventory.is_some()&&!self.inventory_stale&&(!self.refreshable_sources.is_empty()||self.subtree_refresh.iter().any(|r|r.refresh));
            if ui.add_enabled(can,egui::Button::new("Check for new files")).clicked(){
                let path=self.project_path.clone().unwrap();let expected=self.project_revision.clone().unwrap();
                self.refresh_report=None;self.refresh_proposal=None;
                self.spawn_media_review(ctx,"Checking refreshable sources",move||Ok(Work::SourceRefresh(disc_archive::refresh::inspect_saved(&path,&expected)?)));
            }
            if !can{ui.label("Select refreshable sources, scan the initial inventory, resolve provider drafts, and save the project before checking.");}
            if !self.dirty{
                if let Some(report)=&self.refresh_report{
                    ui.label("Snapshot only. Matching path and size do not prove identical content. No file hashing performed.");
                    if !report.history_complete{ui.colored_label(ui.visuals().warn_fg_color,"Recording history incomplete or unlinked; new candidates are not cleared for archiving.");}
                    for warning in &report.warnings{ui.colored_label(ui.visuals().warn_fg_color,warning);}
                    for kind in [Kind::New,Kind::Known,Kind::Recorded,Kind::Changed,Kind::Conflict,Kind::Missing,Kind::HistoryBlocked,Kind::Duplicate,Kind::Declared]{
                        ui.label(format!("{}: {}",kind.label(),report.count(kind)));
                    }
                    let rows:Vec<_>=report.rows.iter().filter(|r|!matches!(r.kind,Kind::Known|Kind::Recorded)).collect();
                    egui::ScrollArea::vertical().id_salt(("refresh_results",settings)).max_height(220.).show_rows(ui,24.,rows.len(),|ui,range|{
                        for i in range{let r=rows[i];ui.label(format!("{} | {} | {} bytes",r.kind.label(),r.entry.archive,r.entry.bytes));}
                    });
                    let can_propose=can&&self.plan.is_some()&&self.burn_requests.is_empty()&&report.history_complete&&report.warnings.is_empty()&&report.count(Kind::New)>0;
                    if ui.add_enabled(can_propose,egui::Button::new("Review additions to plan")).clicked(){
                        let report=report.clone();let path=self.project_path.clone().unwrap();let expected=self.project_revision.clone().unwrap();
                        self.refresh_proposal=None;
                        self.spawn_media_review(ctx,"Reviewing additions and candidate checksums",move||Ok(Work::RefreshProposal(disc_archive::refresh::propose_saved(&path,&expected,&report)?)));
                    }
                }
                if let Some(proposal)=&self.refresh_proposal{
                    ui.separator();ui.strong("Proposed append-only plan update");
                    ui.label(format!("{} additions | {} new discs | {} unassigned | {} matching-content candidates held",proposal.additions.len(),proposal.new_discs.len(),proposal.unassigned.len(),proposal.held_duplicates.len()));
                    ui.label("All existing disc assignments, labels, locks, journal and images are retained. No existing disc is repacked.");
                    egui::ScrollArea::vertical().id_salt(("refresh_delta",settings)).max_height(180.).show(ui,|ui|{
                        for d in &proposal.new_discs{
                            copyable_label(ui,format!("{} | {} files | {} estimated",d.label,d.files.len(),gb(d.estimated_used)));
                            for f in &d.files{copyable_label(ui,format!("{} | {} bytes",f.archive,f.bytes));}
                        }
                        for f in &proposal.held_duplicates{copyable_label(ui,format!("Held matching content: {}",f.archive));}
                        for f in &proposal.unassigned{copyable_label(ui,format!("Unassigned: {}",f.archive));}
                    });
                    let apply=can&&self.burn_requests.is_empty()&&!proposal.additions.is_empty()&&self.project_revision.as_ref()==Some(&proposal.revision);
                    if ui.add_enabled(apply,egui::Button::new("Apply reviewed additions and save project")).clicked(){
                        let proposal=proposal.clone();let path=self.project_path.clone().unwrap();let expected=self.project_revision.clone().unwrap();
                        self.refresh_report=None;self.refresh_proposal=None;self.invalidate_burn_preview();
                        self.spawn_media_review(ctx,"Saving reviewed plan additions",move||{
                            let revision=disc_archive::refresh::apply_saved(&path,&expected,&proposal)?;
                            reload_committed_project(path,revision)
                        });
                    }
                }
            }
        });
    }
    fn manual_archive_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.collapsing("Mark files already archived elsewhere",|ui|{
            ui.label("Owner declarations are not app recordings or verified disc evidence. Fingerprint selected files once; matching versions are excluded from future planning.");
            let can=self.project_path.is_some()&&self.project_revision.is_some()&&!self.project_has_unsaved_work()&&!self.inventory_stale&&self.worker.is_none()&&self.burn_requests.is_empty();
            if editable_field(ui,&mut self.manual_filter,"Filter file or folder name"){self.manual_confirm=false;}
            if editable_field(ui,&mut self.manual_note,"Optional disc/location/reference"){self.manual_confirm=false;}
            let filter=self.manual_filter.trim().to_lowercase();
            let available:Vec<&disc_archive::Entry>=if self.plan.is_none(){
                self.inventory.iter().flat_map(|i|&i.files).collect()
            }else{
                let mut files:Vec<_>=self.refresh_report.iter().flat_map(|r|&r.rows).filter(|r|r.kind==disc_archive::refresh::Kind::New).map(|r|&r.entry).collect();
                if let Some(plan)=&self.plan{
                    files.extend(plan.discs.iter().filter(|d|!d.locked&&disc_archive::jobs::planned_status(d,plan.reserve,&self.history_records,self.history_error.is_some()).pending()).flat_map(|d|&d.files));
                    files.extend(&plan.oversized);
                }
                files
            };
            let selected:Vec<_>=available.into_iter().filter(|f|!filter.is_empty()&&f.archive.to_lowercase().contains(&filter)&&!disc_archive::manual_archive::declared(&self.manual_archive,f)).collect();
            ui.label(format!("{} matching eligible files",selected.len()));
            egui::ScrollArea::vertical().id_salt("manual_candidates").max_height(140.).show_rows(ui,24.,selected.len(),|ui,range|{
                for i in range{copyable_label(ui,selected[i].archive.clone());}
            });
            if self.plan.is_some(){ui.label("Includes new refresh candidates and unlocked pending assignments. The worker checks the saved journal and image metadata before removing any selected assignment; locked, prepared and recorded discs are protected.");}
            ui.label("Before marking assigned files, confirm no unregistered/manual ISO was prepared from those assignments.");
            if !can{ui.label("Save the current project and finish pending work first.");}
            ui.checkbox(&mut self.manual_confirm,"I confirm all matching files were archived elsewhere and any selected pending assignments can be removed.");
            if ui.add_enabled(can&&self.manual_confirm&&!selected.is_empty(),egui::Button::new(format!("Mark all {} matching files",selected.len()))).clicked(){
                let files:Vec<_>=selected.into_iter().cloned().collect();let note=self.manual_note.clone();
                let path=self.project_path.clone().unwrap();let rev=self.project_revision.clone().unwrap();self.manual_confirm=false;
                self.spawn_named(ctx,"Recording external archive declarations",move||{
                    disc_archive::manual_archive::mark_saved(&path,&rev,&files,&note)?;
                    open_project_work(path)
                });
                return;
            }
            ui.separator();
            if ui.add_enabled(can&&self.plan.is_none()&&self.inventory.is_some(),egui::Button::new("Import matching archive history from another project")).clicked(){
                if let Some(other)=rfd::FileDialog::new().add_filter("Saved archive project",&["das","json"]).pick_file(){
                    let path=self.project_path.clone().unwrap();let rev=self.project_revision.clone().unwrap();
                    self.spawn_named(ctx,"Matching external archive history",move||{
                        disc_archive::manual_archive::import_saved(&path,&rev,&other)?;
                        open_project_work(path)
                    });
                    return;
                }
            }
            ui.weak("Import matches current file checksums to prior owner declarations or successful full readbacks. No new recorder or verified status is invented.");
            ui.separator();ui.strong("Shared archive history catalog");
            ui.label(self.shared_history_path.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"Choose one reusable catalog for your projects".into()));
            ui.horizontal_wrapped(|ui|{
                if ui.button("Create shared history catalog").clicked(){
                    if let Some(path)=rfd::FileDialog::new().add_filter("Shared archive history",&["dac"]).set_file_name("shared-history.sqlite.dac").save_file(){
                        self.shared_history_path=Some(path.clone());
                        self.spawn_named(ctx,"Creating shared archive history",move||{disc_archive::shared_history::create(&path)?;Ok(Work::Exported("Shared archive history created".into()))});
                    }
                }
                if ui.button("Choose shared history catalog").clicked(){
                    if let Some(path)=rfd::FileDialog::new().add_filter("Shared archive history",&["dac","sqlite"]).pick_file(){self.shared_history_path=Some(path);}
                }
            });
            if let Some(db)=self.shared_history_path.clone(){
                if ui.add_enabled(can,egui::Button::new("Register / refresh this project in shared history")).clicked(){
                    let path=self.project_path.clone().unwrap();let rev=self.project_revision.clone().unwrap();let db=db.clone();
                    self.spawn_named(ctx,"Registering shared archive evidence",move||{
                        let n=disc_archive::shared_history::register(&db,&path,&rev)?;
                        Ok(Work::Exported(format!("Registered {n} archive evidence entries")))
                    });
                }
                if ui.add_enabled(can&&self.plan.is_none()&&self.inventory.is_some(),egui::Button::new("Import matching files from shared history")).clicked(){
                    let path=self.project_path.clone().unwrap();let rev=self.project_revision.clone().unwrap();
                    self.spawn_named(ctx,"Matching shared archive evidence",move||{
                        disc_archive::shared_history::import(&db,&path,&rev)?;
                        open_project_work(path)
                    });
                    return;
                }
            }
            ui.weak("Register each original project. Re-register after its history changes. Import requires current source evidence; unavailable or stale projects are not used. Local imported declarations are saved snapshots.");
            ui.label(format!("{} external archive declarations",self.manual_archive.len()));
            let mut revoke=None;
            egui::ScrollArea::vertical().id_salt("manual_marks").max_height(180.).show(ui,|ui|{
                for mark in &self.manual_archive{
                    if !filter.is_empty()&&!mark.entry.archive.to_lowercase().contains(&filter){continue;}
                    ui.horizontal_wrapped(|ui|{
                        ui.label(format!("{} | {}",mark.entry.archive,mark.note));
                        if let Some(origin)=&mark.imported_from{ui.weak(format!("Imported: {origin}"));}
                        if ui.add_enabled(can,egui::Button::new("Undo mark (restore to unassigned if omitted)")).clicked(){revoke=Some((mark.entry.source.clone(),mark.entry.archive.clone()));}
                    });
                }
            });
            if let Some((source,archive))=revoke{
                let path=self.project_path.clone().unwrap();let rev=self.project_revision.clone().unwrap();
                self.spawn_named(ctx,"Undoing external archive declaration",move||{
                    disc_archive::manual_archive::revoke_saved(&path,&rev,&source,&archive)?;
                    open_project_work(path)
                });
            }
        });
    }
    fn source_browser_tools_ui(&mut self,ui:&mut egui::Ui){
            ui.weak("Selected paths appear here immediately. Choose another folder to browse without adding it. Expand to inspect one branch at a time.");
            ui.horizontal_wrapped(|ui|{
                if ui.button("Choose browse root").clicked(){if let Some(path)=rfd::FileDialog::new().pick_folder(){
                    if !self.local_browser_roots.contains(&path){self.local_browser_roots.push(path);self.invalidate_local_picker();}
                }}
                if ui.button("Clear browse cache").clicked(){self.local_browser_roots.clear();self.local_browser_cache.clear();self.local_browser_open.clear();self.invalidate_local_picker();}
                ui.weak("Clearing the browse cache does not remove selected paths.");
            });

    }
    fn source_selection_ui(&mut self,ui:&mut egui::Ui,_ctx:&egui::Context){
        let editable=self.plan.is_none();
        if !editable{ui.label("This plan uses the current inventory. Close the plan explicitly before changing its sources.");}
        ui.add_enabled_ui(editable,|ui|{
            ui.add_space(8.0);
            ui.weak("Drop files or folders here, or add paths using the toolbar.");
            ui.horizontal_wrapped(|ui|{
                if ui.button("Add folders").clicked(){if let Some(v)=rfd::FileDialog::new().pick_folders(){for p in v{self.add(p);}}}
                if ui.button("Add files").clicked(){if let Some(v)=rfd::FileDialog::new().pick_files(){for p in v{self.add(p);}}}
            });
            ui.horizontal_wrapped(|ui|{
                let response=ui.add(egui::TextEdit::singleline(&mut self.source_text).hint_text("Enter a local or UNC path").desired_width(340.0));
                editable_menu(ui,&response,&self.source_text);
                let enter=response.lost_focus()&&ui.input(|i|i.key_pressed(egui::Key::Enter));
                if (ui.button("Add path").clicked()||enter)&&!self.source_text.trim().is_empty(){
                    self.add(PathBuf::from(self.source_text.trim()));self.source_text.clear();
                }
            });
            ui.horizontal_wrapped(|ui|{
                ui.strong(format!("{} selected local/network roots",self.sources.len()));
                if ui.add_enabled(!self.sources.is_empty(),egui::Button::new("Clear all local/network selections")).clicked(){self.sources.clear();self.refreshable_sources.clear();self.subtree_refresh.clear();self.source_selection.clear();self.source_changed();}
            });
            ui.collapsing("Browse roots and cache",|ui|self.source_browser_tools_ui(ui));
        });
    }
    fn source_options_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.add_enabled_ui(self.plan.is_none(),|ui|{
            ui.add_space(8.0);
            ui.collapsing("Scan options",|ui|{
            if ui.checkbox(&mut self.hash,"Calculate file checksums (SHA-256)").changed(){self.source_changed();}
            ui.label("Recommended for duplicate detection and verified archive catalog records. Reads every file and may take longer.");
            ui.collapsing("Advanced filters",|ui|{
                ui.label("Include only these extensions (comma separated; empty includes all files)");
                let response=ui.add(egui::TextEdit::singleline(&mut self.extensions).hint_text("mkv, mp4, srt").desired_width(340.0));editable_menu(ui,&response,&self.extensions);if response.changed(){self.source_changed();}
                ui.label("Exclude paths matching glob patterns (one per line)");
                let response=ui.add(egui::TextEdit::multiline(&mut self.exclusions).desired_rows(3).desired_width(340.0));editable_menu(ui,&response,&self.exclusions);if response.changed(){self.source_changed();}
            });
            });
            ui.add_space(8.0);
            if self.plan.is_none()&&!self.media_connections.is_empty(){
                ui.collapsing("Advanced: local-only scan",|ui|self.local_scan_ui(ui,ctx));
            }else{self.local_scan_ui(ui,ctx);}
        });
        ui.collapsing("Advanced source maintenance",|ui|{
            self.source_refresh_ui(ui,ctx,true);
            self.manual_archive_ui(ui,ctx);
        });
    }
    fn local_scan_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
            if ui.add_enabled(!self.sources.is_empty()||!self.media_appended.is_empty(),primary_button(ui,if self.inventory.is_some(){"Rescan selected sources"}else{"Scan selected sources"}).min_size(egui::vec2(190.0,36.0))).clicked(){
                let roots=self.sources.clone();let selection=self.source_selection.clone();
                let options=ScanOptions{extensions:self.extensions.split(',').map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect(),
                    exclude:self.exclusions.lines().map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect(),hash:self.hash};
                if self.media_appended.is_empty(){
                    self.spawn_media_review(ctx,"Scanning sources",move||{
                        let inventory=disc_archive::refresh::scan_selected(&roots,&options,&selection)?;
                        disc_archive::progress::checkpoint()?;
                        Ok(Work::Inventory(inventory))
                    });
                }else if let Some(saved)=self.inventory.clone(){
                    let media=match disc_archive::media_append::active_entries(&self.media_appended,&self.media_relocations){Ok(v)=>v,Err(e)=>{self.status=e.to_string();return;}};let planned=self.plan.is_some();
                    self.spawn_media_review(ctx,"Reconstructing mixed inventory",move||{
                        let mixed=disc_archive::media_append::reconstruct(&saved,disc_archive::refresh::scan_selected(&roots,&options,&selection)?,&media)?;
                        let next=if planned{disc_archive::media_append::preserve_planned_inventory(&saved,mixed)?}else{mixed};
                        disc_archive::progress::checkpoint()?;
                        Ok(Work::MixedInventory(next))
                    });
                }
            }
    }
    // Detailed edits share the same fields as the inline browser, but are
    // not in its cache. Compare even invalid intermediate legacy selections.
    fn detailed_scope_draft_pending(&self)->bool{
        if self.library_inline_id.is_some(){return false;}
        let Some(saved)=self.media_connections.iter().find(|c|c.instance==self.media_instance&&c.service==self.media_service&&c.base_url==self.media_url)else{return false;};
        if let Some(rules)=&self.media_hierarchy{return !rules.matches_scope(&saved.scope);}
        use disc_archive::media::Scope;
        if self.media_scope_empty{return true;}
        if self.media_scope_all{return !saved.scope.is_all();}
        let mut roots:Vec<String>=self.media_scope_roots.lines().map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect();
        let Ok(mut parent_ids)=self.media_scope_ids.split(',').map(str::trim).filter(|s|!s.is_empty()).map(str::parse::<u64>).collect::<Result<Vec<_>,_>>()else{return true;};
        roots.sort();roots.dedup();parent_ids.sort_unstable();parent_ids.dedup();
        let draft=if self.media_scope_paths.is_empty()&&self.media_scope_excluded.is_empty(){Scope::Selected{roots,parent_ids}}
        else if self.media_scope_excluded.is_empty(){Scope::Paths{roots,parent_ids,paths:self.media_scope_paths.iter().cloned().collect()}}
        else{Scope::PathRules{roots,parent_ids,paths:self.media_scope_paths.iter().cloned().collect(),excluded:self.media_scope_excluded.iter().cloned().collect()}};
        let mut original=saved.scope.clone();
        match &mut original{
            Scope::Selected{roots,parent_ids}|Scope::Paths{roots,parent_ids,..}|Scope::PathRules{roots,parent_ids,..}=>{roots.sort();roots.dedup();parent_ids.sort_unstable();parent_ids.dedup();},
            _=>{}
        }
        draft!=original
    }
    fn guard_detailed_scope_transition(&mut self)->bool{
        if self.detailed_scope_draft_pending(){
            self.status="Save or discard the detailed media selection before switching providers. Return to Media managers to resolve the draft.".into();self.status_error=true;return false;
        }
        true
    }
    fn discard_detailed_scope_draft(&mut self){
        if self.worker.is_some()||!self.detailed_scope_draft_pending(){return;}
        if let Some(saved)=self.media_connections.iter().find(|c|c.instance==self.media_instance&&c.service==self.media_service&&c.base_url==self.media_url).cloned(){
            self.load_scope_draft(&saved.scope);self.media_scope_open=false;
            self.status="Detailed selection discarded; saved scope unchanged.".into();self.status_error=false;
        }
    }
    // Compute once per tree frame, rather than comparing potentially large
    // detailed scope rules separately for each visible provider span.
    fn pending_cached_scope_ids(&self)->Vec<String>{
        let mut ids:Vec<_>=self.inline_cache.iter().filter(|(_,cache)|cache.rules.as_ref().is_some_and(|r|!r.matches_scope(&cache.saved.scope))).map(|(id,_)|id.clone()).collect();
        ids.sort();
        ids
    }
    fn cached_tree_edits_allowed(&self)->bool{
        self.worker.is_none()&&!self.global_selection_dirty&&!self.detailed_scope_draft_pending()
    }
    fn provider_scope_drafts_pending(&self)->bool{
        self.detailed_scope_draft_pending()||self.inline_cache.values().any(|cache|cache.rules.as_ref().is_some_and(|rules|!rules.matches_scope(&cache.saved.scope)))
        ||self.library_inline_id.is_some()&&self.media_hierarchy.as_ref().is_some_and(|rules|self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&self.media_instance)).is_some_and(|c|!rules.matches_scope(&c.scope)))
    }
    fn cached_scope_pending(&self,id:&str)->bool{
        self.inline_cache.get(&id.to_ascii_lowercase()).is_some_and(|cache|cache.rules.as_ref().is_some_and(|rules|!rules.matches_scope(&cache.saved.scope)))
    }
    // Resolve the conflicting cached draft without leaving or modifying the
    // detailed editor. This never changes the saved provider or observation.
    fn discard_conflicting_cached_scope(&mut self)->bool{
        if self.worker.is_some()||!self.detailed_scope_draft_pending()||!self.cached_scope_pending(&self.media_instance){return false;}
        let id=self.media_instance.to_ascii_lowercase();
        self.discard_cached_scope_draft(&id);
        true
    }
    fn discard_cached_scope_draft(&mut self,id:&str){
        if self.worker.is_some(){return;}
        let normalized=id.to_ascii_lowercase();let id=normalized.as_str();
        // An active inline draft must be stashed before removing its cache.
        if self.library_inline_id.as_deref()==Some(id){self.stash_inline_tree();}
        if !self.inline_cache.contains_key(id){return;}
        // Drop only this provider\'s browse draft, retaining saved membership,
        // settings, observations and all other providers\' cached selections.
        self.inline_cache.remove(id);
        self.inline_expanded.remove(id);
        if self.picker_focus.as_deref()==Some(id){self.picker_focus=None;}
        self.status="Provider scope draft discarded; saved scope unchanged.".into();self.status_error=false;
    }
    fn apply_provider_scope_drafts(&mut self)->anyhow::Result<usize>{
        use disc_archive::media::{validate_connections,validate_http_trust};
        if self.worker.is_some()||self.global_selection_dirty||!self.burn_requests.is_empty()||self.detailed_scope_draft_pending(){anyhow::bail!("Finish detailed selection, provider membership changes and pending work before applying scopes");}
        self.stash_inline_tree();
        let mut next=self.media_connections.clone();
        let mut changed_ids=Vec::new();
        for (id,cache) in &self.inline_cache{
            let Some(rules)=&cache.rules else{continue;};
            if rules.matches_scope(&cache.saved.scope){continue;}
            let scope=rules.scope();
            let slot=next.iter_mut().find(|c|c.instance.eq_ignore_ascii_case(id)).ok_or_else(||anyhow::anyhow!("Provider draft is no longer attached: {id}"))?;
            if *slot!=cache.saved{anyhow::bail!("Provider draft changed; discard and reopen {id}");}
            slot.scope=scope;slot.validate().map_err(|e|anyhow::anyhow!("Invalid selection for {id}: {e}"))?;
            changed_ids.push(id.clone());
        }
        validate_connections(&next)?;validate_http_trust(&self.media_http_trust,&next)?;
        let changes=changed_ids.len();
        if changes==0{return Ok(0);}
        // Rebind only exact previously validated changed snapshots.
        for id in changed_ids{
            if let Some(cache)=self.inline_cache.get_mut(&id){
                if let Some(c)=next.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)){cache.saved=c.clone();}
            }
        }
        self.media_connections=next;self.dirty=true;
        // Scope application changes whole-service membership indicators too.
        // No pending membership edits are allowed at this action boundary.
        self.reset_provider_membership();
        self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;
        self.refresh_report=None;self.refresh_proposal=None;self.readiness=None;
        self.media_queue.clear();
        self.replace_media_selection(disc_archive::media::ConnectionSettings{instance:String::new(),service:disc_archive::media::Service::Sonarr,base_url:String::new(),mappings:vec![],scope:disc_archive::media::Scope::All});
        self.status=format!("Applied {changes} provider scope draft(s); saved observations and archive plan retained");
        Ok(changes)
    }
    fn initial_source_drafts_pending(&self)->bool{
        self.global_selection_dirty||self.provider_scope_drafts_pending()
    }
    fn prepare_initial_sources(&mut self,ctx:&egui::Context){
        if self.worker.is_some()||self.plan.is_some()||!self.burn_requests.is_empty()||self.initial_source_drafts_pending(){return;}
        let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        let draft=match self.snapshot_for_scan(){Ok(p)=>p,Err(e)=>{self.status=e.to_string();self.status_error=true;return;}};
        // Validate all HTTP authorizations before scanning or saving.
        if draft.media_connections.iter().any(|c|c.base_url.starts_with("http://")&&!draft.media_http_trust.iter().any(|t|t.matches(c))){
            self.status="Authorize each selected HTTP endpoint in settings before checking sources.".into();self.status_error=true;return;
        }
        self.media_proposal=None;self.media_apply_confirm=false;self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;
        self.spawn_media_review(ctx,"Scanning and checking selected sources",move||{
            initial_sources_work(&path,&rev,draft)
        });
    }
    fn create_and_check_sources(&mut self,ctx:&egui::Context){
        if !self.can_create_managed()||self.media_connections.is_empty(){return;}
        let draft=match self.snapshot_for_scan().and_then(|p|{p.validate()?;Ok(p)}){
            Ok(p)=>p,Err(e)=>{self.status=e.to_string();self.status_error=true;return;}
        };
        if draft.media_connections.iter().any(|c|c.base_url.starts_with("http://")&&!draft.media_http_trust.iter().any(|t|t.matches(c))){
            self.status="Authorize each selected HTTP endpoint before checking sources.".into();self.status_error=true;return;
        }
        let Some(path)=rfd::FileDialog::new().add_filter("Disc Archive project",&["das"]).set_file_name("archive.json.das").save_file() else{return;};
        self.stash_inline_tree();
        self.spawn_media_review(ctx,"Creating and checking selected sources",move||{
            disc_archive::progress::checkpoint()?;
            let path=disc_archive::project::normalized_save_path(&path)?;
            disc_archive::project::create_managed_from_selection(&path,&draft)?;
            // Capture the durable project and journal before any cancellable scan.
            let opened=open_project_work(path.clone()).map_err(|e|anyhow::anyhow!("Managed project created at {}; reopen before checking: {e:#}",path.display()))?;
            let checked=match &opened{
                Work::Project(_,saved,_,rev,_)=>match initial_sources_work(&path,rev,saved.clone()){
                    Ok(work)=>work,
                    Err(e)=>Work::Error(format!("Managed project created; source check incomplete: {e:#}. Reopen or retry checking sources.")),
                },
                _=>Work::Error("Managed project created; reopen it before checking sources".into()),
            };
            Ok(Work::CreatedAndChecked(Box::new(opened),Box::new(checked)))
        });
    }
    fn source_results_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.heading("Inventory and scan results");
        if self.project_path.is_none()&&self.project_revision.is_none(){
            ui.group(|ui|{
                ui.strong("Create a managed archive");
                ui.weak("Select sources first, then save a new project and its own recording journal. Choose whether to check sources now.");
                if !self.media_connections.is_empty(){
                    if ui.add_enabled(self.can_create_managed(),primary_button(ui,"Create project and check selected sources")).clicked(){self.create_and_check_sources(ctx);}
                    ui.weak("Creates the project and journal, then explicitly scans and checks the selected providers. Cancellation leaves the created project available. No plan is applied.");
                    if ui.add_enabled(self.can_create_managed(),egui::Button::new("Create project only")).clicked(){self.create_managed_project_dialog(ctx);}
                }else if ui.add_enabled(self.can_create_managed(),primary_button(ui,"Create managed project from selections")).clicked(){self.create_managed_project_dialog(ctx);}
                if self.initial_source_drafts_pending(){ui.weak("Apply or discard provider drafts before creating the project.");}
            });
        }
        if self.inventory_stale{
            ui.group(|ui|{ui.strong("Sources or scan options changed");ui.label("The previous inventory is retained for reference only. Rescan before planning or saving a project.");});
        }
        let ready=self.inventory_ready();
        if self.plan.is_none()&&!self.media_connections.is_empty(){
            let report=self.source_check.as_ref().filter(|(revision,_)|self.project_revision.as_ref()==Some(revision)).map(|(_,rows)|rows.clone());
            let can_review=self.initial_review_ready();
            ui.group(|ui|{
                ui.strong("Initial mixed-source review");
                let can_scan=self.project_path.is_some()&&self.project_revision.is_some()&&self.worker.is_none()&&self.burn_requests.is_empty()&&!self.initial_source_drafts_pending();
                let scan_button=if can_review{egui::Button::new("Scan and check selected sources again")}else{primary_button(ui,"Scan and check selected sources")};
                if ui.add_enabled(can_scan,scan_button.min_size(egui::vec2(200.,36.))).clicked(){self.prepare_initial_sources(ctx);}
                ui.weak("Scans local selections, saves the project and explicitly checks each configured provider. No plan is applied.");
                if self.initial_source_drafts_pending(){ui.weak("Apply or discard all provider selection drafts first.");}
                if self.project_path.is_none(){ui.weak("A managed saved project is required for inventory observations and plan review. Browsing does not require a saved project.");}
                ui.separator();
                ui.strong("Source check results");
                if let Some(rows)=&report{
                    egui::Grid::new("source_check_results").striped(true).show(ui,|ui|{
                        for label in ["Source","Status","Files / size","Needs attention"]{ui.strong(label);}ui.end_row();
                        for row in rows{
                            ui.label(&row.instance);
                            let status=if row.complete(){"Ready"}else if row.state=="Complete"{"File issues"}else{row.state};
                            if row.complete(){ui.label(status);}else{ui.colored_label(ui.visuals().warn_fg_color,status);}
                            if let Some(c)=&row.counts{
                                ui.label(format!("{} / {}",c.files,gb(c.bytes)));ui.label(format!("{} blocked; {} changes",c.blocked,c.changes));
                            }else{ui.label("-");ui.label("-");}
                            ui.end_row();
                            if !row.detail.is_empty(){ui.label("");ui.label(egui::RichText::new(&row.detail).small()).on_hover_text(&row.detail);ui.end_row();}
                        }
                    });
                }else{ui.weak("No result loaded for this saved revision. Check selected sources or inspect saved observations offline.");}
                if ui.add_enabled(!self.dirty&&!self.initial_source_drafts_pending()&&self.worker.is_none()&&self.project_path.is_some()&&self.project_revision.is_some(),egui::Button::new("Inspect saved source status (offline)")).clicked(){
                    if let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone()){
                        let connections=self.media_connections.clone();
                        self.spawn_media_review(ctx,"Inspecting saved source status",move||{
                            let mut rows=Vec::new();
                            for c in &connections{
                                disc_archive::progress::checkpoint()?;
                                let row=match disc_archive::media_inventory::load(&path,&revision,c){
                                    Ok(view)=>SourceCheckRow{instance:c.instance.clone(),state:if view.stale||view.identity_changed{"Stale"}else if view.snapshot.is_none(){"Not checked"}else{"Complete"},counts:view.snapshot.as_ref().map(disc_archive::media_inventory::SourceCounts::from_snapshot),detail:if view.stale{"Prior observation only; explicitly check selected sources".into()}else{String::new()}},
                                    Err(e)=>SourceCheckRow{instance:c.instance.clone(),state:"Failed",counts:None,detail:e.to_string()},
                                };rows.push(row);
                            }
                            Ok(Work::SavedSourceSummary(revision,rows))
                        });
                    }
                }
                ui.weak("Review uses saved observations offline. Nothing is added to the archive until you explicitly apply a reviewed plan.");
                ui.collapsing("Review limits and details",|ui|{
                    ui.label(format!("Metadata preflight: up to {} files. Checksum and plan transactions: up to {} candidates. File issues are listed before checksums; failed or stale checks must be repeated.",disc_archive::media_append::MAX_PREFLIGHT,disc_archive::media_append::MAX_BATCH));
                });
                let review_button=if can_review{primary_button(ui,"Review all saved sources")}else{egui::Button::new("Review all saved sources")};
                if ui.add_enabled(can_review,review_button).clicked(){
                    if let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone()){
                        self.media_proposal=None;self.media_apply_confirm=false;self.combined_hold=None;self.hold_selected.clear();self.hold_exclude=None;
                        let shared=self.shared_history_path.clone();
                        self.spawn_media_review(ctx,"Reviewing saved mixed sources",move||Ok(Work::InitialMediaProposal(disc_archive::media_append::review_all_saved_scopes(&path,&rev,shared.as_deref())?)));
                    }
                }
                if !can_review{ui.weak("Save selections and load complete source status before reviewing. Failed or stale checks need attention.");}
            });
        }
        self.combined_hold_ui(ui);
        if self.media_proposal_workspace()==Some(0)&&self.media_proposal_review_ui(ui){self.start_confirmed_media_append(ctx);}
        self.physical_summary_ui(ui,ctx);
        let mut duplicates=None;
        if let Some(i)=&self.inventory{
            let summary=self.inventory_filter.summary(&i.files);
            let (total_bytes,all_hashed)=(summary.bytes,summary.all_hashed);
            ui.separator();
            ui.heading(if self.inventory_stale{"Previous scan results"}else{"Scan results"});
            ui.horizontal_wrapped(|ui|{
                ui.strong(format!("{} files",i.files.len()));
                ui.separator();ui.label(format!("{} excluded",i.excluded.len()));
                ui.separator();ui.label(format!("{} errors",i.errors.len()));
                ui.separator();ui.label(gb(total_bytes));
            });
            ui.collapsing("Local inventory by archive root",|ui|{
                let totals=self.inventory_filter.root_totals(&i.files);
                ui.weak("Grouped by saved archive root name; same-named roots are combined.");
                egui::ScrollArea::vertical().id_salt("local_root_totals").max_height(180.).show_rows(ui,24.,totals.len(),|ui,range|{
                    for j in range{
                        let (name,count,bytes)=&totals[j];
                        ui.horizontal(|ui|{
                            ui.label(format!("{count} files | {}",gb(*bytes)));
                            ui.add(egui::Label::new(name.as_str()).truncate()).on_hover_text(name.as_str());
                        });
                    }
                });
            });
            if !self.duplicate_groups.is_empty(){ui.weak(format!("{} previously reviewed local duplicate groups",self.duplicate_groups.len()));}
            if !i.errors.is_empty(){ui.strong("Resolve scan errors before creating a plan.");}
            for e in i.errors.iter().take(20){ui.colored_label(ui.visuals().error_fg_color,e);}
            if i.errors.len()>20{ui.label("Save inventory for the complete error report.");}
            ui.horizontal_wrapped(|ui|{
                if self.plan.is_none()&&!self.media_connections.is_empty(){
                    ui.weak("Use the initial mixed-source review above for a combined plan.");
                }
                if ui.add_enabled(ready,egui::Button::new(if self.plan.is_none()&&!self.media_connections.is_empty(){"Plan local files only"}else{"Continue to disc planner"}).min_size(egui::vec2(200.0,36.0))).clicked(){self.tab=1;}
                if ui.add_enabled(ready&&all_hashed,egui::Button::new("Review duplicate content")).clicked(){duplicates=Some(i.files.clone());}
            });
            if !all_hashed{ui.label("For duplicate review, scan with file checksums enabled.");}
            editable_field(ui,&mut self.inventory_search,"Search archive paths");
            self.inventory_filter.refresh(&i.files,&self.inventory_search);
            let count=self.inventory_filter.count(i.files.len());
            ui.label(format!("{count} matching files"));
            egui::ScrollArea::vertical().id_salt("inventory").max_height(350.).show_rows(ui,30.,count,|ui,range|{
                for j in range{let f=&i.files[self.inventory_filter.index(j)];copyable_label(ui,format!("{}  |  {}",f.archive,gb(f.bytes)));}
            });
            ui.collapsing("Excluded paths",|ui|{
                egui::ScrollArea::vertical().id_salt("exclusions").max_height(180.).show_rows(ui,30.,i.excluded.len(),|ui,range|{for j in range{ui.label(&i.excluded[j]);}});
            });
        }else{
            ui.add_space(14.0);
            ui.label(egui::RichText::new("Ready when you are").size(20.0).strong());
            ui.label("Scan selected sources to see file counts, exclusions, total size and any errors.");
            ui.add_space(10.0);
            ui.weak("File checksums are optional. Enable SHA-256 for duplicate content review.");
            ui.set_min_height(180.0);
        }
        if let Some(files)=duplicates{self.spawn_named(ctx,"Reviewing duplicates",move||Ok(Work::Duplicates(disc_archive::duplicates(&files))));}
    }
    fn physical_summary_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        if self.sources.is_empty()||self.inventory.is_none(){return;}
        ui.collapsing("Individual physical source totals",|ui|{
            ui.weak("Resolve selected root paths explicitly; network roots may be contacted for metadata. No file content scan.");
            let can=!self.dirty&&!self.inventory_stale&&self.worker.is_none()&&self.project_path.is_some()&&self.project_revision.is_some();
            if ui.add_enabled(can,egui::Button::new("Resolve source totals")).clicked(){
                if let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone()){
                    self.physical_summary=None;
                    self.spawn_media_review(ctx,"Resolving physical source totals",move||{
                        let summary=disc_archive::refresh::physical_source_summary(&path,&revision)?;
                        Ok(Work::PhysicalSourceSummary(revision,summary))
                    });
                }
            }
            if let Some((rev,summary))=&self.physical_summary{
                if self.dirty||self.inventory_stale||self.project_revision.as_ref()!=Some(rev){ui.weak("Earlier saved inventory; resolve again after saving.");return;}
                egui::ScrollArea::vertical().id_salt("physical_source_totals").max_height(180.).show_rows(ui,26.,summary.rows.len(),|ui,range|{
                    for n in range{
                        let (path,resolved,total)=&summary.rows[n];
                        ui.horizontal(|ui|{
                            ui.label(if *resolved{"Resolved"}else{"Unavailable"});
                            ui.label(format!("{} files | {}",total.files,gb(total.bytes)));
                            ui.add(egui::Label::new(path.display().to_string()).truncate()).on_hover_text(path.display().to_string());
                        });
                    }
                });
                ui.label(format!("Ambiguous: {} | Unmatched: {} | Accepted media: {}",summary.ambiguous.files,summary.unmatched.files,summary.media.files));
                if summary.ambiguous.files>0{ui.weak("Unavailable or overlapping roots prevent definite attribution; files are not silently assigned to a guessed source.");}
            }
        });
    }
    fn combined_hold_ui(&mut self,ui:&mut egui::Ui){
        let Some(hold)=&self.combined_hold else{return;};
        let current=!self.dirty&&self.project_revision.as_ref()==Some(&hold.revision)&&!self.initial_source_drafts_pending()&&self.worker.is_none()&&self.plan.is_none()&&self.burn_requests.is_empty();
        let mut open=None;let mut exclude=None;let mut mapping_editor=None;
        ui.group(|ui|{
            ui.strong(format!("Resolve {} held media candidates",hold.rows.len()));
            ui.weak("Resolve source and filter issues first, then review content matches. No automatic duplicate keeper is chosen and no source files are deleted.");
            if !current{ui.weak("Results refer to earlier saved selections; save and recheck before using them.");}
            editable_field(ui,&mut self.hold_filter,"Filter by service or path");
            let term=self.hold_filter.to_lowercase();
            let rows:Vec<_>=hold.rows.iter().filter(|r|term.is_empty()||r.remote_path.to_lowercase().contains(&term)||r.selection.settings.instance.to_lowercase().contains(&term)).collect();
            ui.horizontal_wrapped(|ui|{
                ui.label(format!("{} selected across all filters",self.hold_selected.len()));
                if ui.button("Clear selection").clicked(){self.hold_selected.clear();}
                if ui.add_enabled(current&&!self.hold_selected.is_empty(),egui::Button::new("Review selected exclusions")).clicked(){
                    let chosen:Vec<_>=hold.rows.iter().filter(|r|self.hold_selected.contains(&(r.selection.settings.instance.to_ascii_lowercase(),r.selection.file_id))).cloned().collect();
                    self.hold_exclude=Some(chosen);
                }
            });
            egui::ScrollArea::vertical().id_salt("combined_hold_rows").max_height(280.).show_rows(ui,48.,rows.len(),|ui,range|{
                for index in range{
                    let row=rows[index];let report=&row.evidence;
                    ui.push_id((&row.selection.settings.instance,row.selection.file_id),|ui|{
                        ui.horizontal_wrapped(|ui|{
                            let key=(row.selection.settings.instance.to_ascii_lowercase(),row.selection.file_id);
                            let supported=matches!(&row.selection.settings.scope,disc_archive::media::Scope::All|disc_archive::media::Scope::Hierarchy(_));
                            let mut checked=self.hold_selected.contains(&key);
                            if ui.add_enabled(current&&supported&&(checked||self.hold_selected.len()<disc_archive::media_append::MAX_BATCH),egui::Checkbox::without_text(&mut checked)).changed(){
                                if checked{self.hold_selected.insert(key);}else{self.hold_selected.remove(&key);}
                            }
                            let name=row.remote_path.rsplit(|c|c=='/'||c=='\\').next().unwrap_or(&row.remote_path);
                            ui.menu_button("Actions",|ui|{
                                if ui.button("Copy path").clicked(){ui.ctx().copy_text(row.remote_path.clone());ui.close_menu();}
                                if ui.add_enabled(current,egui::Button::new("Repair provider mappings")).clicked(){mapping_editor=Some(row.selection.settings.clone());ui.close_menu();}
                                if ui.add_enabled(current,egui::Button::new("Select sources")).clicked(){open=Some(row.selection.settings.clone());ui.close_menu();}
                                if ui.add_enabled(current&&supported,egui::Button::new("Exclude this file")).clicked(){exclude=Some(row.clone());ui.close_menu();}
                            });
                            ui.add(egui::Label::new(format!("{} | {}",row.selection.settings.instance,name)).truncate()).on_hover_text(&row.remote_path);
                        });
                        let mut reasons=Vec::new();
                        if row.local_duplicates>0{reasons.push(format!("{} local content matches",row.local_duplicates));}
                        if row.media_duplicates>0{reasons.push(format!("{} other media content matches",row.media_duplicates));}
                        if let Some(report)=report{
                            if report.confirmed_readbacks>0{reasons.push(format!("{} verified archive matches",report.confirmed_readbacks));}
                            if report.owner_declarations+report.imported_declarations>0{reasons.push("Archive declarations".into());}
                            if report.folder_overlap||report.other_mapping_overlap||report.planned_overlap||report.same_snapshot_alias{reasons.push("Source overlap / alias".into());}
                            if report.unresolved_roots>0{reasons.push("Unresolved roots".into());}
                        }
                        if let Some(issue)=&row.scope_issue{reasons.push(issue.clone());}
                        let reason=reasons.join("; ");
                        ui.add(egui::Label::new(egui::RichText::new(&reason).small()).truncate()).on_hover_text(format!("{reason}\nParent {} / file {} / SHA-256 {}",row.parent_id,row.selection.file_id,report.as_ref().map(|r|r.sha256.as_str()).unwrap_or("Not reviewed")));
                    });
                }
            });
            ui.weak("Select individual rows across providers, then review selected exclusions. Legacy scopes require explicit selection edits. Check sources again after changes.");
        });
        if let Some(row)=exclude{self.hold_exclude=Some(vec![row]);}
        if let Some(rows)=self.hold_exclude.clone(){
            let mut confirmed=false;let mut cancel=false;
            egui::Window::new("Confirm archive exclusion").id(egui::Id::new("hold_exclusion_confirm")).resizable(true).show(ui.ctx(),|ui|{
                ui.strong(format!("Exclude {} explicitly selected files?",rows.len()));
                egui::ScrollArea::vertical().id_salt("confirmed_exclusion_list").max_height(220.).show_rows(ui,26.,rows.len(),|ui,range|{
                    for index in range{let row=&rows[index];ui.label(format!("{} | {}",row.selection.settings.instance,row.remote_path)).on_hover_text(&row.remote_path);}
                });
                ui.weak("All selected paths are excluded together or none are saved. No automatic duplicate keeper is chosen. Original files and observations are retained; check the new scopes explicitly.");
                ui.horizontal_wrapped(|ui|{
                    confirmed=ui.add_enabled(current,egui::Button::new("Confirm and save exclusion")).clicked();
                    cancel=ui.button("Cancel").clicked();
                });
            });
            if cancel{self.hold_exclude=None;}
            if confirmed{
                self.hold_exclude=None;
                if let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone()){
                    self.spawn_named(ui.ctx(),"Saving reviewed source exclusion",move||{
                        disc_archive::media_append::exclude_held_files(&path,&rev,&rows)?;
                        open_project_work(path)
                    });
                }
            }
        }
        if let Some(c)=open{
            if self.media_connections.contains(&c){
                self.global_provider_expanded=true;
                self.inline_expanded.insert(c.instance.to_ascii_lowercase());
                self.status="Provider expanded; discover its library or open cached branches to refine the selection.".into();
            }
        }
        if let Some(saved)=mapping_editor{self.open_provider_mapping_editor(saved);}
    }
    fn planner_media_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        studio_card(ui,|ui|{
            ui.heading("Media and distribution");
            ui.label("Choose a media preset or enter your own capacities. Follow inserted media below to use measured writable space.");
            if self.follow_media{ui.weak("Manual capacity presets are disabled while following a recorder.");}
            ui.horizontal_wrapped(|ui|{
                for &(name,bytes) in MEDIA{
                    let selected=self.capacities==bytes.to_string();
                    if ui.add_enabled(!self.follow_media,egui::Button::new(name).selected(selected).min_size(egui::vec2(52.0,32.0))).clicked(){
                        self.capacities=bytes.to_string();self.dirty=true;
                    }
                }
            });
            ui.label(format!("Planned media: {}",caps(&self.capacities).map(|v|v.into_iter().map(gb).collect::<Vec<_>>().join(", ")).unwrap_or_else(|_|"Invalid capacity".into())));
            ui.label(format!("Reserve per disc: {}",self.reserve.parse::<u64>().map(|b|format!("{:.2} MB",b as f64/1e6)).unwrap_or_else(|_|"Invalid reserve".into())));
            ui.collapsing("Advanced exact capacity and reserve (bytes)",|ui|{
                ui.label("Capacity sequence; last capacity repeats");
                let response=ui.add_enabled(!self.follow_media,egui::TextEdit::singleline(&mut self.capacities).desired_width(340.0));if response.enabled(){editable_menu(ui,&response,&self.capacities);}if response.changed(){self.dirty=true;}
                ui.horizontal_wrapped(|ui|{
                    ui.label("Reserve per disc (bytes)");
                    let response=ui.add_enabled(self.plan.is_none(),egui::TextEdit::singleline(&mut self.reserve).desired_width(140.0));if response.enabled(){editable_menu(ui,&response,&self.reserve);}if response.changed(){self.dirty=true;}
                });
            });
            if self.plan.is_some(){ui.label("The current plan's reserve is fixed during replanning.");}
            let prior=self.strategy;
            egui::ComboBox::from_label("Distribution method").selected_text(strategy_label(self.strategy)).show_ui(ui,|ui|{
                for mode in [Strategy::Sequential,Strategy::Folder,Strategy::Maximum,Strategy::Hybrid]{
                    ui.selectable_value(&mut self.strategy,mode,strategy_label(mode));
                }
            });
            if prior!=self.strategy{self.dirty=true;}
            ui.label(strategy_description(self.strategy));
            ui.horizontal_wrapped(|ui|{
                if ui.add_enabled(self.inventory_ready()&&self.plan.is_none()&&(!self.follow_media||self.monitored_capacity().is_some()),primary_button(ui,"Create disc plan").min_size(egui::vec2(160.,36.))).clicked(){self.begin_plan(ctx,false);}
                if ui.add_enabled(self.inventory_ready()&&!self.follow_media,egui::Button::new("Compare strategies")).clicked(){self.begin_plan(ctx,true);}
                if ui.add_enabled(self.plan.is_some()&&!self.follow_media,egui::Button::new("Replan unlocked discs")).clicked(){
                    match caps(&self.capacities){
                        Ok(c)=>{let p=self.plan.as_ref().unwrap().clone();let mode=self.strategy;let pattern=self.pattern.clone();self.spawn(ctx,move||Ok(Work::Plan(editing::replan(&p,&c,mode,Some(&pattern))?)));}
                        Err(e)=>self.status=e.to_string(),
                    }
                }
            });
        });
    }
    fn detected_media_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        studio_card(ui,|ui|{
            ui.heading("Inserted media / automatic capacity");
            ui.label("Use the selected recorder's reported writable space. This is read-only; no recording occurs.");
            if ui.checkbox(&mut self.follow_media,"Follow inserted media").changed(){
                self.media_checked=None;self.media_message.clear();
                if !self.follow_media{self.auto_replan_media=false;}
            }
            ui.weak("Read-only refresh every 15 seconds while Disc planner is open.");
            if ui.button("Refresh recorders and media").clicked(){self.refresh_drive_snapshot(ctx);return;}
            let auto_allowed=self.auto_replan_allowed();
            if !auto_allowed{self.auto_replan_media=false;}
            if ui.add_enabled(self.follow_media&&auto_allowed,egui::Checkbox::new(&mut self.auto_replan_media,"Automatically replan unlocked discs before image/burn work")).changed(){
                self.media_checked=None;
            }
            if self.follow_media{
                ui.weak("Without automatic replan, detected capacity updates new plans; existing plans require explicit replan. Monitoring runs only in this workspace. Compare strategies is available in manual capacity mode.");
                if !auto_allowed{ui.colored_label(ui.visuals().warn_fg_color,"Automatic replan disabled because image or journal work exists in this session.");}
                if !self.media_message.is_empty(){ui.label(&self.media_message);}
            }
            let Some(d)=&self.drives else{ui.label("No recorder snapshot yet. Refresh to select a recorder.");return;};
            let previous=self.planning_recorder.clone();
            if self.planning_recorder.is_none()&&d.recorders.len()==1{
                self.planning_recorder=Some(d.recorders[0].id.clone());
            }
            let selected=self.planning_recorder.as_ref().and_then(|id|d.recorders.iter().find(|r|&r.id==id));
            let name=selected.map(|r|format!("{} {}",r.product,r.paths.join(", "))).unwrap_or_else(||"Select recorder".into());
            egui::ComboBox::from_id_salt("planning_recorder").selected_text(name).show_ui(ui,|ui|{
                for r in &d.recorders{
                    ui.selectable_value(&mut self.planning_recorder,Some(r.id.clone()),format!("{} {}",r.product,r.paths.join(", ")));
                }
            });
            if previous!=self.planning_recorder{self.media_checked=None;self.media_message.clear();self.burn_previews.clear();self.burn_confirm=false;self.verify_confirm=false;}
            let reserve=self.plan.as_ref().map(|p|p.reserve).or_else(||self.reserve.trim().parse().ok());
            let estimate=self.planning_recorder.as_ref().zip(reserve).and_then(|(id,reserve)|disc_archive::optical::planning_capacity(d,id,reserve).ok());
            if let Some(bytes)=estimate{
                let medium=self.planning_recorder.as_ref().and_then(|id|d.recorders.iter().find(|r|&r.id==id)).and_then(|r|r.media.as_ref()).map(|m|m.type_name()).unwrap_or("Unknown");
                ui.strong(format!("{medium} | {} writable",gb(bytes)));
                if let Some(reserve)=reserve{ui.label(format!("{} after planner reserve",gb(bytes.saturating_sub(reserve))));}
                if let Some(p)=&self.plan{
                    let mismatch=p.discs.iter().filter(|disc|disc.capacity!=bytes).count();
                    if mismatch>0{ui.colored_label(ui.visuals().warn_fg_color,format!("{mismatch} planned discs use a different capacity. Review locked discs and regenerate any affected images."));}
                }
            }else{ui.label("Select an eligible blank write-once medium with enough capacity for the reserve.");}
            if let Some(rec)=self.planning_recorder.as_ref().and_then(|id|d.recorders.iter().find(|r|&r.id==id)){
                if let Some(m)=&rec.media{
                    ui.label(m.details());
                    if let Some(reason)=m.rejection(){ui.colored_label(ui.visuals().warn_fg_color,reason);}
                }else if let Some(error)=&rec.inspection_error{ui.colored_label(ui.visuals().warn_fg_color,error);}
            }
            let existing=self.plan.is_some();
            if existing{ui.colored_label(ui.visuals().warn_fg_color,"Applying will replan unlocked discs only. Locked assignments stay unchanged; old images are not resized.");}
            if ui.add_enabled(estimate.is_some(),primary_button(ui,if existing{"Detect and replan unlocked discs"}else{"Detect and use writable capacity"})).clicked(){
                let id=self.planning_recorder.clone().unwrap();
                let reserve=reserve.unwrap();let old=self.plan.clone();let strategy=self.strategy;let pattern=self.pattern.clone();
                self.drives=None;self.invalidate_burn_preview();self.verify_confirm=false;
                self.spawn(ctx,move||{
                    let d=disc_archive::optical::discover()?;
                    let bytes=disc_archive::optical::planning_capacity(&d,&id,reserve)?;
                    let plan=old.as_ref().map(|p|editing::replan(p,&[bytes],strategy,Some(&pattern))).transpose()?;
                    Ok(Work::DetectedCapacity(d,bytes,plan))
                });
            }
            ui.weak("The writer independently rechecks inserted media and rejects images that do not fit. Monitoring never writes, ejects, or resizes an existing ISO.");
        });
    }
    fn can_inspect_saved_images(&self)->bool{
        self.plan.is_some()&&self.project_path.is_some()&&self.project_revision.is_some()&&!self.dirty&&self.history_link.is_some()&&self.history_error.is_none()&&self.worker.is_none()
    }
    fn inspect_saved_images(&mut self,ctx:&egui::Context){
        if !self.can_inspect_saved_images(){return;}
        let path=self.project_path.clone().unwrap();let revision=self.project_revision.clone().unwrap();
        self.readiness=None;
        self.spawn_named(ctx,"Inspecting saved project images",move||{
            let result=(||->anyhow::Result<_>{
                let (project,current)=disc_archive::project::load_revision(&path)?;
                if current!=revision{anyhow::bail!("Saved project changed; reopen first");}
                batch::project_readiness(&project)
            })();
            Ok(Work::ReadyDiscs(result.map_err(|e|format!("{e:#}"))))
        });
    }
    fn image_association_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        ui.horizontal_wrapped(|ui|{
            if ui.add_enabled(self.can_inspect_saved_images(),egui::Button::new("Check saved image references")).clicked(){self.inspect_saved_images(ctx);}
            ui.weak("Checks manifest and receipt metadata only; no image payload verification or recording.");
        });
        if self.dirty{ui.weak("Save project changes before checking image associations.");}
        else if let Some(result)=&self.readiness{match result{
            Ok(list)=>{ui.label(format!("{} pending discs with matching metadata | {} unavailable or incompatible image references",list.discs.iter().filter(|d|d.request.is_some()).count(),list.unavailable_images));}
            Err(e)=>{ui.colored_label(ui.visuals().warn_fg_color,e);}
        }}
    }
    fn planner_readiness_ui(&mut self,ui:&mut egui::Ui){
        studio_card(ui,|ui|{
            ui.heading("Archive readiness");
            ui.label(egui::RichText::new("01  Inventory").small().strong().weak());
            if self.inventory_ready(){
                ui.label(egui::RichText::new("Ready to plan").size(21.0).strong().color(accent(ui)));
            }else if self.plan.is_some(){ui.strong("Existing plan loaded");}
            else{
                ui.colored_label(ui.visuals().warn_fg_color,"A scanned inventory is required");
                ui.label("Scan valid sources or import a saved inventory from the Project menu.");
                if ui.add(primary_button(ui,"Go to sources")).clicked(){self.tab=0;}
            }
            if let Some(i)=&self.inventory{
                let bytes=self.inventory_filter.summary(&i.files).bytes;
                ui.label(format!("{} files | {}",i.files.len(),gb(bytes)));
            }
            ui.separator();
            ui.label(egui::RichText::new("02  Distribution").small().strong().weak());
            if let Some(p)=&self.plan{ui.strong(format!("{} planned discs",p.discs.len()));ui.label(format!("{} unassigned files",p.oversized.len()));}
            else{ui.label("Choose media and distribution method to create a plan.");}
            ui.separator();
            ui.label(egui::RichText::new("03  Images").small().strong().weak());
            ui.label("Review assignments and verify images before writing.");
        });
    }
    fn planner_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        workspace_heading(ui,"02 / DISC PLANNER","Plan your optical archive","Choose media, compare distribution methods and review every assigned file before creating images.");
        ui.horizontal_wrapped(|ui|{
            if ui.button("Library / sources").clicked(){self.tab=0;}
            if ui.button("Review recording history").clicked(){self.tab=9;}
        });
        // The recorder controls must appear in the first visible portion of the planner.
        if ui.available_width()>=850.0{
            ui.columns(2,|cols|{
                self.planner_media_ui(&mut cols[0],ctx);
                self.detected_media_ui(&mut cols[1],ctx);
            });
        }else{
            self.detected_media_ui(ui,ctx);
            self.planner_media_ui(ui,ctx);
        }
        self.planner_readiness_ui(ui);
        self.image_association_ui(ui,ctx);
        let associations=checked_image_associations(self.dirty,self.readiness.as_ref());
        let Some(p)=self.plan.as_mut() else{return;};
        let history_unavailable=self.history_error.is_some();
        let statuses:std::collections::BTreeMap<_,_>=p.discs.iter().map(|d|(d.number,disc_archive::jobs::planned_status(d,p.reserve,&self.history_records,history_unavailable))).collect();
        let pending=p.discs.iter().filter(|d|!d.files.is_empty()&&statuses[&d.number].pending()).count();
        let verified=statuses.values().filter(|&&v|v==disc_archive::jobs::PlannedStatus::Verified).count();
        ui.label(format!("{verified} historically verified discs | {pending} pending nonempty discs"));
        ui.add_space(8.0);
        let assigned:usize=p.discs.iter().map(|d|d.files.len()).sum();
        let used:u128=p.discs.iter().map(|d|d.estimated_used as u128).sum();
        let usable:u128=p.discs.iter().map(|d|d.capacity.saturating_sub(p.reserve) as u128).sum();
        studio_card(ui,|ui|{
            ui.heading("Distribution overview");
            ui.horizontal_wrapped(|ui|{
                ui.strong(format!("{} discs",p.discs.len()));ui.separator();
                ui.label(format!("{assigned} assigned files"));ui.separator();
                ui.label(format!("{} unassigned",p.oversized.len()));ui.separator();
                ui.label(format!("{} locked",p.discs.iter().filter(|d|d.locked).count()));
            });
            ui.add(egui::ProgressBar::new(utilization(used,usable)).text(format!("{:.2} / {:.2} GB usable",used as f64/1e9,usable as f64/1e9)));
            ui.label(format!("Current plan: {}. Includes estimated filesystem overhead; reserved space excluded.",strategy_label(p.strategy)));
            if !p.oversized.is_empty(){ui.colored_label(ui.visuals().warn_fg_color,"Resolve unassigned files before archiving the entire collection.");}
            if let Some(next)=p.discs.iter().find(|d|!d.files.is_empty()&&statuses[&d.number].pending()&&!associations.get(&d.number).is_some_and(|(_,ready)|*ready)){
                // Navigation only. The image workspace still performs its own
                // explicit eligibility checks and requires a separate action.
                let label=format!("Review image preparation: {}",next.label);
                if ui.add(primary_button(ui,&label)).clicked(){self.image_disc=next.number;self.tab=7;}
            }else if ui.button("Review existing images / verify image").clicked(){self.tab=7;}
            if self.dirty{ui.weak("Save project changes before managed image creation.");}
        });
        ui.collapsing("Disc names and capacity adjustments",|ui|{
            ui.horizontal_wrapped(|ui|{
                ui.label("Naming pattern");
                if editable_field(ui,&mut self.pattern,""){self.dirty=true;}
                if ui.button("Apply to unlocked discs").clicked(){self.status=editing::rename(p,&self.pattern).map(|_|{self.dirty=true;"Names updated".to_owned()}).unwrap_or_else(|e|e.to_string());}
            });
            if ui.button("Add empty disc (first capacity)").clicked(){self.status=caps(&self.capacities).and_then(|c|editing::add_disc(p,c[0])).map(|_|{self.dirty=true;"Disc added".into()}).unwrap_or_else(|e|e.to_string());}
        });
        ui.add_space(8.0);
        ui.heading("Discs");
        let previous=self.selected;
        if ui.selectable_label(self.selected.is_none(),format!("Unassigned files ({})",p.oversized.len())).clicked(){self.selected=None;}
        ui.vertical(|ui|{ui.set_max_width((ui.available_width()-18.).max(80.));
        let mut render_discs=|ui:&mut egui::Ui,range:std::ops::Range<usize>|{
            for j in range{
                let d=&p.discs[j];let available=d.capacity.saturating_sub(p.reserve);
                ui.vertical(|ui|{
                    ui.horizontal_wrapped(|ui|{
                        if ui.selectable_label(self.selected==Some(d.number),egui::RichText::new(&d.label).strong()).clicked(){self.selected=Some(d.number);}
                        ui.label(format!("{} files",d.files.len()));
                        let state=statuses[&d.number];
                        if state.pending(){ui.label(state.label());if let Some((label,_))=associations.get(&d.number){ui.weak(label);}else{match named_image_reference_count(d,&self.prepared_images){0=>{ui.weak("No named reference; association not checked");},1=>{ui.weak("Named reference only; check association");},_=>{ui.colored_label(ui.visuals().warn_fg_color,"Ambiguous names; check association");}}}}else{ui.strong(state.label());}
                        if d.locked{ui.strong("Locked");}
                    });
                    ui.add(egui::ProgressBar::new(utilization(d.estimated_used as u128,available as u128)).text(format!("{} used / {} usable | {} free",gb(d.estimated_used),gb(available),gb(available.saturating_sub(d.estimated_used)))));
                });
            }
        };
        if p.discs.len()<=3{render_discs(ui,0..p.discs.len());}
        else{egui::ScrollArea::vertical().id_salt("discs").max_height(300.).show_rows(ui,80.,p.discs.len(),render_discs);}
        });
        if previous!=self.selected{self.planner_folder=None;self.move_path.clear();}
        let locked=self.selected.and_then(|n|p.discs.iter().find(|d|d.number==n)).is_some_and(|d|d.locked);
        if let Some(n)=self.selected{
            if p.discs.iter().any(|d|d.number==n){
                if ui.button(if locked{"Unlock selected disc"}else{"Lock selected disc"}).clicked(){self.status=editing::set_lock(p,n,!locked).map(|_|{self.dirty=true;"Lock updated".into()}).unwrap_or_else(|e|e.to_string());}
            }
        }
        ui.separator();
        ui.heading(match self.selected.and_then(|n|p.discs.iter().find(|d|d.number==n)){Some(d)=>format!("Files on {}",d.label),None=>"Unassigned files".into()});
        editable_field(ui,&mut self.search,"Search archive paths");
        let filter=self.search.to_lowercase();
        let entries=if let Some(n)=self.selected{p.discs.iter().find(|d|d.number==n).map(|d|d.files.as_slice()).unwrap_or(&[])}else{p.oversized.as_slice()};
        let folders=folder_counts(entries);
        if self.planner_folder.as_ref().is_some_and(|name|!folders.contains_key(name.as_str())){self.planner_folder=None;}
        ui.collapsing("Browse folders",|ui|{
            if ui.selectable_label(self.planner_folder.is_none(),"All folders").clicked(){self.planner_folder=None;}
            let groups:Vec<_>=folders.iter().collect();
            egui::ScrollArea::vertical().id_salt("planner_folders").max_height(180.).show_rows(ui,30.,groups.len(),|ui,range|{
                for j in range{
                    let (name,count)=groups[j];
                    if ui.selectable_label(self.planner_folder.as_deref()==Some(*name),format!("{} ({count})",if name.is_empty(){"Root files"}else{*name})).clicked(){self.planner_folder=Some((*name).to_owned());}
                }
            });
        });
        let visible:Vec<_>=entries.iter().filter(|f|{
            self.planner_folder.as_deref().is_none_or(|folder|folder==archive_folder(&f.archive))&&(filter.is_empty()||f.archive.to_lowercase().contains(&filter))
        }).collect();
        ui.label(format!("{} matching files",visible.len()));
        if visible.is_empty(){ui.label("No files match the current view.");}
        egui::ScrollArea::vertical().id_salt("files").max_height(260.).show_rows(ui,30.,visible.len(),|ui,range|{
            for j in range{let f=visible[j];if ui.selectable_label(self.move_path==f.archive,format!("{} | {}",f.archive,gb(f.bytes))).clicked(){self.move_path=f.archive.clone();}}
        });
        studio_card(ui,|ui|{
            ui.heading("Move a file to another disc");
            ui.label("Select a file above or enter its exact archive path. Locked discs cannot be changed.");
            editable_field(ui,&mut self.move_path,"Archive path");
            let eligible:Vec<_>=p.discs.iter().filter(|d|!d.locked&&Some(d.number)!=self.selected).collect();
            if !eligible.iter().any(|d|d.number==self.destination){self.destination=eligible.first().map(|d|d.number).unwrap_or(0);}
            let target_label=eligible.iter().find(|d|d.number==self.destination).map(|d|d.label.as_str()).unwrap_or("No unlocked destination");
            egui::ComboBox::from_label("Destination disc").selected_text(target_label).show_ui(ui,|ui|{
                for d in &eligible{ui.selectable_value(&mut self.destination,d.number,format!("{} - {} free",d.label,gb(d.capacity.saturating_sub(p.reserve).saturating_sub(d.estimated_used))));}
            });
            let ready=!self.move_path.is_empty()&&self.destination!=0;
            if ui.add_enabled(ready,egui::Button::new("Move selected file")).clicked(){
                match editing::move_file(p,&self.move_path,self.destination){
                    Ok(())=>{self.dirty=true;self.status="File moved".into();self.move_path.clear();}
                    Err(e)=>self.status=e.to_string(),
                }
            }
        });
    }
    fn comparison_ui(&mut self,ui:&mut egui::Ui){
        ui.heading("Compare distribution strategies");
        ui.label("Compare estimates using the same inventory, capacity sequence and reserve. The current plan is not changed.");
        if self.comparison.is_empty(){
            ui.label("No comparison yet. Generate one in the disc planner.");
        }else{
            for s in &self.comparison{
                ui.group(|ui|{
                    ui.heading(strategy_label(s.strategy));
                    ui.label(strategy_description(s.strategy));
                    ui.horizontal_wrapped(|ui|{
                        ui.strong(format!("{} discs",s.discs));ui.label(format!("{} assigned",s.files));ui.label(format!("{} unassigned",s.unassigned));ui.label(format!("{} split folders",s.split_folders));
                    });
                    ui.add(egui::ProgressBar::new(utilization(s.estimated_used_bytes,s.capacity_bytes)).text(format!("{:.2} / {:.2} GB nominal capacity",s.estimated_used_bytes as f64/1e9,s.capacity_bytes as f64/1e9)));
                });
            }
        }
        if ui.button("Return to disc planner").clicked(){self.tab=1;}
    }
    fn duplicates_ui(&mut self,ui:&mut egui::Ui){
        ui.heading("Review duplicate content");
        ui.label("Groups have matching SHA-256 and file size. No files are removed or omitted automatically.");
        if self.duplicate_groups.is_empty(){ui.label("No duplicate groups displayed. Scan with checksums and run duplicate review from Sources.");}
        else{ui.strong(format!("{} duplicate groups",self.duplicate_groups.len()));}
        for (i,group) in self.duplicate_groups.iter().enumerate(){
            ui.collapsing(format!("Group {} - {} files",i+1,group.len()),|ui|{for path in group{ui.label(path);}});
        }
        if ui.button("Return to sources").clicked(){self.tab=0;}
    }

}
impl Studio{
    fn run_media_action(&mut self,ctx:&egui::Context,c:disc_archive::media::ConnectionSettings,action:MediaAction){
        if matches!(action,MediaAction::Store|MediaAction::Delete){self.settings_open=true;self.status="Change shared credentials only in Application settings.".into();return;}
        let trusted=self.media_http_trust.iter().any(|t|t.matches(&c));
        if self.dirty||self.worker.is_some()||!self.media_connections.contains(&c)||!media_action_allowed(&c,action,trusted,self.media_delete){return;}
        let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone()) else{return;};
        let allow_http=trusted;self.media_http=false;self.media_delete=false;
        if action==MediaAction::Review{self.media_result_stale=true;}
        let run=move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                check_saved_media(&path,&revision,&c)?;
                if matches!(action,MediaAction::Test|MediaAction::Discover|MediaAction::Review)&&c.base_url.starts_with("http://")&&!disc_archive::project::load_revision(&path)?.0.media_http_trust.iter().any(|t|t.matches(&c)){anyhow::bail!("Save explicit HTTP authorization before connecting");}
                if action==MediaAction::Load{return Ok(MediaActionResult::Snapshot(disc_archive::media_inventory::load(&path,&revision,&c)?,None));}
                #[cfg(windows)]{
                    use disc_archive::media_api as api;
                    let result=match action{
                        MediaAction::Store=>anyhow::bail!("Change shared credentials only in Application settings"),
                        MediaAction::Delete=>anyhow::bail!("Change shared credentials only in Application settings"),
                        MediaAction::Test=>{
                            let key=api::load_key(&c)?;let mut get=api::WindowsGet::new(&c,key,allow_http)?;
                            MediaActionResult::Version(api::detect(&c,&mut get)?)
                        }
                        MediaAction::Discover=>{
                            let key=api::load_key(&c)?;let mut get=api::WindowsGet::new(&c,key,allow_http)?;
                            MediaActionResult::Library(api::discover_library(&c,&mut get)?)
                        }
                        MediaAction::Review=>{
                            use disc_archive::media_inventory as inv;
                            let attempt=inv::begin(&path,&revision,&c)?;
                            let fetched=(||->anyhow::Result<_>{
                                let key=api::load_key(&c)?;let mut get=api::WindowsGet::new(&c,key,allow_http)?;
                                inv::refresh(&attempt,&mut get)
                            })();
                            if fetched.is_err(){inv::fail(&attempt)?;}
                            let view=inv::load(&path,&revision,&c)?;
                            MediaActionResult::Snapshot(view,fetched.err().map(|e|format!("Inventory refresh failed; prior complete snapshot retained: {e}")))
                        }
                        MediaAction::Load=>unreachable!(),
                    };
                    check_saved_media(&path,&revision,&c)?;
                    Ok(result)
                }
                #[cfg(not(windows))]{let _=(action,allow_http);anyhow::bail!("Media manager connection requires Windows");}
            })().map_err(|e|e.to_string());
            Ok(Work::MediaResult(c,result))
        };
        if matches!(action,MediaAction::Review|MediaAction::Discover){self.spawn_media_review(ctx,"Media manager request",run);}
        else{self.spawn_named(ctx,"Media manager request",run);}
    }
    fn browse_media_paths(&mut self,ctx:&egui::Context,saved:disc_archive::media::ConnectionSettings,mut draft:disc_archive::media::ConnectionSettings,branch:Option<u64>){
        use disc_archive::media::Scope;
        if self.dirty||self.worker.is_some()||!self.media_connections.contains(&saved)||saved.instance!=draft.instance||saved.service!=draft.service||saved.base_url!=draft.base_url||saved.mappings!=draft.mappings{return;}
        let trusted=self.media_http_trust.iter().any(|t|t.matches(&saved));
        if !media_action_allowed(&saved,MediaAction::Discover,trusted,false){return;}
        let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone()) else{return;};
        draft.scope=if let Some(id)=branch{Scope::Selected{roots:vec![],parent_ids:vec![id]}}else{match draft.scope{
            Scope::Paths{roots,parent_ids,..}|Scope::PathRules{roots,parent_ids,..}=>Scope::Selected{roots,parent_ids},
            Scope::Hierarchy(_)=>Scope::All,
            other=>other
        }};
        if branch.is_none(){self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();}
        self.spawn_media_review(ctx,"Browsing selected media paths",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                check_saved_media(&path,&revision,&saved)?;draft.validate()?;
                #[cfg(windows)]{
                    use disc_archive::media_api as api;
                    let p=disc_archive::project::load_revision(&path)?.0;
                    if saved.base_url.starts_with("http://")&&!p.media_http_trust.iter().any(|t|t.matches(&saved)){anyhow::bail!("Save HTTP authorization before browsing");}
                    let key=api::load_key(&saved)?;let mut get=api::WindowsGet::new(&saved,key,trusted)?;
                    let records=api::browse_parent_files(&draft,&mut get)?;
                    let trees=build_parent_trees(records)?;
                    check_saved_media(&path,&revision,&saved)?;
                    Ok(MediaActionResult::Browse(trees,branch))
                }
                #[cfg(not(windows))]{anyhow::bail!("Media manager connection requires Windows");}
            })().map_err(|e|e.to_string());
            Ok(Work::MediaResult(saved,result))
        });
    }
    fn review_media_checksum(&mut self,ctx:&egui::Context,c:disc_archive::media::ConnectionSettings,file_id:u64){
        if self.dirty||self.worker.is_some()||self.media_result_stale{return;}
        let (Some(path),Some(revision),Some(id))=(self.project_path.clone(),self.project_revision.clone(),self.media_observation_id) else{return;};
        let shared=self.shared_history_path.clone();
        self.media_match=None;self.media_proposal=None;self.media_apply_confirm=false;
        self.spawn_media_review(ctx,"Review selected media checksum",move||{
            let result=disc_archive::media_inventory::review_and_store(&path,&revision,&c,id,file_id,shared.as_deref()).map(|e|MediaActionResult::Match(e.report)).map_err(|e|e.to_string());
            Ok(Work::MediaResult(c,result))
        });
    }
    fn acknowledge_media(&mut self,ctx:&egui::Context,c:disc_archive::media::ConnectionSettings,event:disc_archive::media_inventory::PendingChange,ack:bool){
        if self.dirty||self.worker.is_some()||self.media_result_stale||!self.media_ack_confirm{return;}
        let (Some(path),Some(rev),Some(id))=(self.project_path.clone(),self.project_revision.clone(),self.media_observation_id) else{return;};
        self.media_ack_confirm=false;self.media_proposal=None;self.media_apply_confirm=false;
        self.spawn_named(ctx,"Acknowledge selected media change",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                if ack{disc_archive::media_inventory::acknowledge(&path,&rev,&c,id,&event)?;}
                else{disc_archive::media_inventory::reverse_acknowledgement(&path,&rev,&c,id,&event)?;}
                Ok(MediaActionResult::Snapshot(disc_archive::media_inventory::load(&path,&rev,&c)?,None))
            })().map_err(|e|e.to_string());Ok(Work::MediaResult(c,result))
        });
    }
    fn propose_media(&mut self,ctx:&egui::Context,c:disc_archive::media::ConnectionSettings,files:Vec<u64>,review_keys:bool){
        if self.dirty||self.worker.is_some()||self.media_result_stale||!self.burn_requests.is_empty(){return;}
        let (Some(path),Some(rev),Some(id))=(self.project_path.clone(),self.project_revision.clone(),self.media_observation_id) else{return;};
        self.media_proposal=None;self.media_apply_confirm=false;
        let shared=self.shared_history_path.clone();
        self.spawn_media_review(ctx,"Review media append proposal",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                if review_keys{
                    disc_archive::media_inventory::review_batch_and_store(&path,&rev,&c,id,&files,shared.as_deref())?;
                }
                Ok(MediaActionResult::MediaProposal(disc_archive::media_append::propose_batch(&path,&rev,&c,id,&files)?))
            })().map_err(|e|e.to_string());
            Ok(Work::MediaResult(c,result))
        });
    }
    fn propose_media_queue(&mut self,ctx:&egui::Context){
        if self.dirty||self.worker.is_some()||!self.burn_requests.is_empty()||self.media_queue.is_empty(){return;}
        let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        let queue=self.media_queue.clone();let shared=self.shared_history_path.clone();let c=queue[0].settings.clone();
        self.media_proposal=None;self.media_apply_confirm=false;
        self.spawn_media_review(ctx,"Review cross-instance media proposal",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                disc_archive::media_append::review_selections(&path,&rev,&queue,shared.as_deref())?;
                Ok(MediaActionResult::MediaProposal(disc_archive::media_append::propose_selections(&path,&rev,&queue)?))
            })().map_err(|e|e.to_string());Ok(Work::MediaResult(c,result))
        });
    }
    fn media_version_instance_reset(&mut self){self.media_version_proposal=None;self.media_version_confirm=false;}
    fn propose_version_action(&mut self,ctx:&egui::Context,s:disc_archive::media_append::Selection){
        if self.dirty||self.worker.is_some()||self.media_result_stale||!self.burn_requests.is_empty(){return;}
        let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        self.media_version_instance_reset();
        self.spawn_media_review(ctx,"Review version change",move||{
            let result=disc_archive::media_append::propose_version(&path,&rev,&s).map(MediaActionResult::VersionProposal).map_err(|e|e.to_string());
            Ok(Work::MediaResult(s.settings,result))
        });
    }
    fn media_version_action(&mut self,ctx:&egui::Context,s:disc_archive::media_append::Selection,bind:bool){
        if self.project_has_unsaved_work()||self.worker.is_some()||self.media_result_stale||!self.burn_requests.is_empty(){return;}
        let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        let shared=self.shared_history_path.clone();self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;
        self.spawn_named(ctx,"Review media source provenance",move||{
            if bind{disc_archive::media_append::bind_legacy(&path,&rev,&s)?;return open_project_work(path);}
            let result=disc_archive::media_append::review_version(&path,&rev,&s,shared.as_deref()).map(MediaActionResult::VersionReview).map_err(|e|e.to_string());
            Ok(Work::MediaResult(s.settings,result))
        });
    }
    fn load_scope_draft(&mut self,scope:&disc_archive::media::Scope){
        use disc_archive::media::Scope;
        self.media_hierarchy=match scope{Scope::All=>Some(disc_archive::media::HierarchyRules::new(true)),Scope::Hierarchy(rules)=>Some(rules.clone()),_=>None};
        self.media_scope_all=scope.is_all();self.media_scope_roots.clear();self.media_scope_ids.clear();self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;
        if let Scope::Selected{roots,parent_ids}|Scope::Paths{roots,parent_ids,..}|Scope::PathRules{roots,parent_ids,..}=scope{
            self.media_scope_roots=roots.join("\n");self.media_scope_ids=parent_ids.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
        }
        if let Scope::Paths{paths,..}|Scope::PathRules{paths,..}=scope{self.media_scope_paths=paths.iter().cloned().collect();}
        if let Scope::PathRules{excluded,..}=scope{self.media_scope_excluded=excluded.iter().cloned().collect();}
    }
    fn rebuild_media_tree(&mut self){
        self.media_unified_rows=self.media_library.as_ref().map(|library|unified_library_rows(library,&self.media_library_groups,&self.media_parent_trees,&self.media_library_collapsed,&self.media_parent_collapsed,&self.media_owner_path_collapsed)).unwrap_or_default();
    }
    // Selecting a saved service is a local UI operation, not a request or project edit.
    fn select_saved_media(&mut self,c:disc_archive::media::ConnectionSettings){
        if !self.guard_detailed_scope_transition(){return;}
        self.replace_media_selection(c);
    }
    // Internal reset after a validated scope/membership transaction. Its old
    // editor snapshot is no longer a draft against the newly applied settings.
    fn replace_media_selection(&mut self,c:disc_archive::media::ConnectionSettings){
        // Switching to another workspace/provider must not overwrite an
        // active inline scope. stash_inline_tree takes the ID before saving.
        self.stash_inline_tree();
        self.library_inline_id=None;
        self.media_service=c.service;self.media_instance=c.instance;self.media_url=c.base_url;
        self.media_mappings=c.mappings.into_iter().map(|m|(m.remote_root,m.local_root.display().to_string())).collect();
        self.load_scope_draft(&c.scope);
        self.media_scope_open=false;self.media_library=None;self.media_library_groups.clear();self.media_library_collapsed.clear();
        self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();
        self.media_http=false;self.media_delete=false;self.media_remove_confirm=false;self.media_ack_confirm=false;self.media_apply_confirm=false;
        self.media_result=None;self.media_observation_id=None;self.media_result_stale=true;self.media_result_status.clear();self.media_result_filter.clear();self.media_result_page=0;
        self.media_selected.clear();self.media_match=None;self.media_proposal=None;self.media_version_review=None;self.media_version_instance_reset();self.media_unresolved.clear();self.media_history.clear();self.media_audit.clear();self.media_audit_page=0;self.media_change_page=0;self.media_show_ack=false;self.media_preview.clear();
    }
    fn hierarchical_media_ui(&mut self,ui:&mut egui::Ui,branch_request:&mut Option<u64>){
        let Some(rules)=self.media_hierarchy.as_mut() else{return;};
        // Explicit parent rules cover unloaded descendants. Mixed is shown
        // as a separate state, not a checked box that hides exclusions.
        let mixed=!rules.uniform();
        let mut all=rules.all&&!mixed;
        if ui.add(egui::Checkbox::new(&mut all,"Entire service").indeterminate(mixed)).changed(){
            *rules=disc_archive::media::HierarchyRules::new(all);
        }
        if ui.button("Clear selection").clicked(){*rules=disc_archive::media::HierarchyRules::new(false);}
        ui.weak("Expand a show, movie or artist to load its files. Selection inherits to unseen descendants; expanding does not change selection.");
        let Some(library)=&self.media_library else{ui.label("Discover the library to see its contents; the entire service can be selected without discovery.");return;};
        let mut rebuild=false;
        egui::ScrollArea::vertical().id_salt("hierarchical_media_tree").max_height(430.).show_rows(ui,26.,self.media_unified_rows.len(),|ui,range|{
            for i in range{
                let row=self.media_unified_rows[i];
                ui.push_id(("hierarchy",row),|ui|ui.horizontal(|ui|{
                    match row{
                        LibraryTreeRow::Root(group)=>{
                            if ui.small_button(if self.media_library_collapsed.contains(&group){">"}else{"v"}).clicked(){if !self.media_library_collapsed.remove(&group){self.media_library_collapsed.insert(group);}rebuild=true;}
                            if let Some(root)=library.roots.get(group){
                                let (effective,partial)=rules.root_checkbox_state(root,library.parents.iter().filter_map(|item|item.path.as_deref().map(|p|(item.id,p))));
                                let mut checked=effective&&!partial;
                                if ui.add(egui::Checkbox::new(&mut checked,root).indeterminate(partial)).changed(){
                                    rules.set_listed_root(root,checked,library.parents.iter().filter_map(|item|item.path.as_deref().map(|p|(item.id,p))));
                                }
                            }else{ui.label("Other / unadvertised root");}
                        }
                        LibraryTreeRow::Parent(index)=>{
                            let item=&library.parents[index];
                            ui.add_space(20.);
                            let loaded=self.media_parent_trees.contains_key(&item.id);
                            if ui.add_enabled(loaded||(!self.dirty&&self.worker.is_none()),egui::Button::new(if !loaded||self.media_parent_collapsed.contains(&item.id){">"}else{"v"}).small()).clicked(){
                                if !loaded{*branch_request=Some(item.id);}else{if !self.media_parent_collapsed.remove(&item.id){self.media_parent_collapsed.insert(item.id);}rebuild=true;}
                            }
                            let (effective,partial)=rules.parent_checkbox_state(item.id,item.path.as_deref());
                            let mut checked=effective&&!partial;
                            let response=ui.add(egui::Checkbox::new(&mut checked,&item.title).indeterminate(partial));
                            if response.changed(){rules.set_parent(item.id,item.path.as_deref(),checked);}
                            response.context_menu(|ui|{if ui.button("Copy title").clicked(){ui.ctx().copy_text(item.title.clone());ui.close_menu();}if let Some(path)=&item.path{if ui.button("Copy path").clicked(){ui.ctx().copy_text(path.clone());ui.close_menu();}}});
                        }
                        LibraryTreeRow::Path{parent,row,depth}=>{
                            let(path,directory)=&self.media_parent_trees[&parent][row];ui.add_space((40+depth.min(24)*16) as f32);
                            if *directory{if ui.small_button(if owner_path_collapsed(&self.media_owner_path_collapsed,parent,path){">"}else{"v"}).clicked(){toggle_owner_path(&mut self.media_owner_path_collapsed,parent,path);rebuild=true;}}else{ui.add_space(20.);}
                            let (effective,partial)=rules.path_checkbox_state(parent,path);let mut checked=effective&&!partial;
                            let name=path.rsplit('/').next().unwrap_or(path);
                            let response=ui.add(egui::Checkbox::new(&mut checked,name).indeterminate(partial));
                            if response.changed(){rules.set_path(parent,path,checked);}
                            response.context_menu(|ui|{if ui.button("Copy path").clicked(){ui.ctx().copy_text(path.clone());ui.close_menu();}});
                        }
                    }
                }));
            }
        });
        if rebuild{self.rebuild_media_tree();}
    }
    fn media_settings_ui(&mut self,ui:&mut egui::Ui){
        workspace_heading(ui,"LIBRARY / MEDIA MANAGERS","Media managers","Choose a saved service, select media, check changes, then review archive additions.");
        ui.group(|ui|{
            use disc_archive::media::{Service,ConnectionSettings,Mapping};
            ui.strong("Saved media services");
            let mut chosen=None;
            ui.horizontal_wrapped(|ui|{
                for c in &self.media_connections{
                    let active=self.media_instance==c.instance&&self.media_service==c.service&&self.media_url==c.base_url;
                    if ui.selectable_label(active,format!("{} | {}",c.service.label(),c.instance)).clicked(){chosen=Some(c.clone());}
                }
            });
            if let Some(c)=chosen{if self.guard_detailed_scope_transition(){self.select_saved_media(c);self.media_config_open=false;}}
            self.media_config_open=false;
            if !self.global_registry_attempted&&self.registry_reload_allowed(){self.reload_global_registry();}
            if self.global_registry.as_ref().is_some_and(|r|r.services.is_empty()){ui.label("No media services configured. Open Application settings to configure Sonarr, Radarr or Lidarr.");}
            if self.media_connections.is_empty(){ui.label("No saved project service selection. Choose configured services in Library / sources.");}
            ui.horizontal_wrapped(|ui|{
                if ui.button("Application settings").clicked(){self.settings_open=true;}
                if ui.button("Library / sources").clicked(){self.tab=0;}
            });
            if self.detailed_scope_draft_pending(){
                ui.strong("Detailed media selection pending. Save or discard before changing providers or project revision.");
                if self.cached_scope_pending(&self.media_instance){
                    ui.weak("A separate Library selection for this provider is also pending. Choose which draft to keep; saved selection is unchanged.");
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new("Keep detailed draft; discard conflicting Library draft")).clicked(){self.discard_conflicting_cached_scope();}
                }
                if self.global_selection_dirty{
                    ui.weak("Provider membership changes are pending. Save is blocked until the conflict is resolved.");
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new("Keep detailed draft; discard membership changes")).clicked(){self.discard_conflicting_membership();}
                }
                ui.horizontal_wrapped(|ui|{
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new("Resume detailed selection")).clicked(){self.media_scope_open=true;self.media_config_open=false;}
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new("Discard detailed selection")).clicked(){self.discard_detailed_scope_draft();}
                });
            }
            if self.media_config_open{ui.weak("Configuration draft. Selecting another saved service replaces unsaved draft edits; saved settings and archive history are retained.");}
            else if self.media_instance.is_empty(){ui.label("Choose a saved service above to open its last saved inventory or select media.");}
            ui.separator();
            if self.media_config_open{
            ui.label("Service setup. API keys remain in Windows Credential Manager; requests never modify the service.");
            ui.horizontal_wrapped(|ui|{
                if ui.add_enabled(self.worker.is_none(),egui::Button::new("Open service profile library")).clicked(){
                    match local_service_profile_library(false){
                        Ok(dir)=>{if let Some(path)=rfd::FileDialog::new().set_directory(dir).add_filter("Service profile",&["json"]).pick_file(){
                            self.spawn_named(ui.ctx(),"Loading reusable service profile",move||Ok(Work::ServiceProfile(disc_archive::media::ServiceProfile::load(&path)?.connection()?)));
                        }},
                        Err(e)=>{self.status=format!("Service profile library unavailable: {e}. Save a profile to the library first, or import a portable profile.");self.status_error=true;}
                    }
                }
                if ui.add_enabled(self.worker.is_none(),egui::Button::new("Import portable service profile")).clicked(){
                    if let Some(path)=rfd::FileDialog::new().add_filter("Service profile",&["json"]).pick_file(){
                        self.spawn_named(ui.ctx(),"Loading reusable service profile",move||Ok(Work::ServiceProfile(disc_archive::media::ServiceProfile::load(&path)?.connection()?)));
                    }
                }
            });
            ui.weak("The per-user service profile library is shared across projects. Import only fills a draft; project selection and HTTP trust remain separate.");
            let mut retry=self.media_retry_seconds.unwrap_or(30);
            if ui.horizontal(|ui|{
                ui.label("Network root retry budget (seconds)");
                ui.add(egui::DragValue::new(&mut retry).range(0..=120)).changed()
            }).inner{self.media_retry_seconds=Some(retry);self.dirty=true;}
            ui.weak("0 = one attempt. Native Windows I/O may block longer than the retry budget.");
            }
            let mut audit_request=false;let mut remove_request=None;
            if !self.media_config_open{
            ui.collapsing("Advanced: project-wide acknowledgement audit",|ui|{
            if ui.add_enabled(!self.dirty&&self.worker.is_none()&&self.project_path.is_some(),egui::Button::new("Load project-wide acknowledgement audit")).clicked(){audit_request=true;}
            ui.collapsing(format!("Audit actions ({} rows)",self.media_audit.len()),|ui|{
                let(page,last,_)=disc_archive::media_inventory::page_bounds(self.media_audit.len(),self.media_audit_page);self.media_audit_page=page;
                ui.horizontal(|ui|{
                    if ui.add_enabled(page>0,egui::Button::new("Previous audit page")).clicked(){self.media_audit_page-=1;}
                    ui.label(format!("Page {} of {}",self.media_audit_page+1,last+1));
                    if ui.add_enabled(page<last,egui::Button::new("Next audit page")).clicked(){self.media_audit_page+=1;}
                });
                for a in self.media_audit.iter().skip(self.media_audit_page*100).take(100){
                    ui.label(format!("{} | settings {} | #{} | observation {} | UTC ms {} | {:?} {:?} -> {:?} | {}",a.instance,a.settings_sha256,a.sequence,a.observation_id,a.utc_ms,a.kind,a.before_id,a.after_id,if a.acknowledged{"Acknowledged"}else{"Reversed"}));
                }
            });
            });}
            let mut checksum_request=None;let mut ack_request=None;let mut propose_request=None;let mut apply_request=false;let mut queue_request=false;let mut version_request=None;let mut version_propose=None;let mut version_apply=None;
            if !self.media_config_open{
            ui.collapsing(format!("Cross-instance selection ({} of {})",self.media_queue.len(),disc_archive::media_append::MAX_BATCH),|ui|{
                egui::ScrollArea::vertical().id_salt("media_queue_rows").max_height(160.).show_rows(ui,22.,self.media_queue.len(),|ui,range|{
                    for index in range{let s=&self.media_queue[index];ui.label(format!("{} | observation {} | file {}",s.settings.instance,s.observation_id,s.file_id));}
                });
                if ui.button("Clear cross-instance selection").clicked(){self.media_queue.clear();self.media_proposal=None;self.media_apply_confirm=false;}
                if ui.add_enabled(!self.dirty&&self.worker.is_none()&&!self.media_queue.is_empty()&&self.burn_requests.is_empty(),egui::Button::new("Review cross-instance batch")).clicked(){queue_request=true;}
            });
            if self.media_proposal_workspace()==Some(13){apply_request=self.media_proposal_review_ui(ui);}
            }
            let before=(self.media_service,self.media_instance.clone(),self.media_url.clone(),self.media_mappings.clone(),self.media_scope_all,self.media_scope_roots.clone(),self.media_scope_ids.clone(),self.media_scope_paths.clone(),self.media_scope_excluded.clone(),self.media_scope_empty,self.media_hierarchy.clone());
            if self.media_config_open{
            ui.strong("Connection details");
            egui::ComboBox::from_id_salt("media_service").selected_text(self.media_service.label()).show_ui(ui,|ui|{
                for service in [Service::Sonarr,Service::Radarr,Service::Lidarr]{ui.selectable_value(&mut self.media_service,service,service.label());}
            });
            editable_field(ui,&mut self.media_instance,"Unique instance ID");
            editable_field(ui,&mut self.media_url,"Server URL (http/https, no credentials)");
            if before.0!=self.media_service||before.1!=self.media_instance||before.2!=self.media_url{
                self.media_result=None;self.media_observation_id=None;self.media_result_stale=true;
                self.media_hierarchy=Some(disc_archive::media::HierarchyRules::new(true));self.media_scope_all=true;self.media_scope_roots.clear();self.media_scope_ids.clear();self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;self.media_library=None;self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();self.media_scope_open=false;
            }
            ui.label("Remote media root / local drive or network path");
            let mut remove_mapping=None;
            for (i,(remote,local)) in self.media_mappings.iter_mut().enumerate(){
                ui.push_id(("mapping",i),|ui|{ui.horizontal_wrapped(|ui|{
                    editable_field(ui,remote,"Remote root");
                    editable_field(ui,local,"Local drive or UNC path");
                    if ui.button("Browse").clicked(){if let Some(path)=rfd::FileDialog::new().pick_folder(){*local=path.display().to_string();}}
                    if ui.button("Remove").clicked(){remove_mapping=Some(i);}
                });});
            }
            if let Some(i)=remove_mapping{self.media_mappings.remove(i);}
            if ui.button("Add mapping").clicked(){self.media_mappings.push((String::new(),String::new()));}
            }
            let mut browse_request=false;let mut branch_request=None;let mut discover_request=false;let mut save_scope_request=false;
            if self.media_scope_open{
                let mut open=true;
                egui::Window::new("Select media libraries").id(egui::Id::new("media_scope_window")).open(&mut open).default_size([720.,520.]).resizable(true).show(ui.ctx(),|ui|{
                    ui.label("Select roots and library items, then browse their subfolders and files. Roots and explicit items together mean intersection.");
                    if ui.add_enabled(!self.dirty&&self.worker.is_none(),egui::Button::new("Discover / refresh library tree")).clicked(){discover_request=true;}
                    if self.media_hierarchy.is_none(){
                        ui.weak("Existing saved scope uses legacy intersection rules. Keep it unchanged, or explicitly start a new hierarchical selection draft.");
                        if ui.button("Start new hierarchical selection (empty draft)").clicked(){self.media_hierarchy=Some(disc_archive::media::HierarchyRules::new(false));self.media_scope_empty=false;}
                    }
                    if self.media_hierarchy.is_some(){
                        self.hierarchical_media_ui(ui,&mut branch_request);
                    }else{
                    let filters_allowed=media_filter_changes_allowed(&self.media_scope_paths,&self.media_scope_excluded,self.media_scope_empty);
                    if ui.add_enabled(filters_allowed,egui::Checkbox::new(&mut self.media_scope_all,"All libraries")).changed(){
                        self.media_scope_roots.clear();self.media_scope_ids.clear();self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();
                    }
                    if ui.add_enabled(filters_allowed,egui::Button::new("Clear selection")).clicked(){self.media_scope_all=false;self.media_scope_roots.clear();self.media_scope_ids.clear();self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;self.media_tree_rows.clear();self.media_tree_visible.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.rebuild_media_tree();}
                    ui.horizontal_wrapped(|ui|{
                        if ui.add_enabled(!self.dirty&&self.worker.is_none()&&self.media_library.is_some(),egui::Button::new("Load subfolders and files")).clicked(){browse_request=true;}
                        if ui.add_enabled(!media_filter_changes_allowed(&self.media_scope_paths,&self.media_scope_excluded,self.media_scope_empty),egui::Button::new("Clear path restriction (whole libraries)")).clicked(){self.media_scope_paths.clear();self.media_scope_excluded.clear();self.media_scope_empty=false;}
                    });
                    ui.weak("Root and library checkboxes are explicit filters (intersection when both are selected). Use Clear selection to rebuild an intersection without its final root or library filter. Clear path restrictions explicitly before changing filters. Folder/file rules apply across all selected libraries sharing that path.");
                    if let Some(library)=&self.media_library{
                        let mut changed=false;let mut rebuild=false;
                        let restricted=!media_filter_changes_allowed(&self.media_scope_paths,&self.media_scope_excluded,self.media_scope_empty);
                        egui::ScrollArea::vertical().id_salt("unified_media_tree").max_height(430.).show_rows(ui,26.,self.media_unified_rows.len(),|ui,range|{
                            for i in range{
                                ui.push_id(("unified_media",self.media_unified_rows[i]),|ui|ui.horizontal(|ui|{
                                    match self.media_unified_rows[i]{
                                        LibraryTreeRow::Root(group)=>{
                                            if ui.small_button(if self.media_library_collapsed.contains(&group){">"}else{"v"}).clicked(){if !self.media_library_collapsed.remove(&group){self.media_library_collapsed.insert(group);}rebuild=true;}
                                            if let Some(root)=library.roots.get(group){
                                                let mut checked=self.media_scope_roots.lines().any(|p|same_media_path(p.trim(),root));
                                                let root_count=self.media_scope_roots.lines().filter(|p|!p.trim().is_empty()).count();
                                                let id_count=self.media_scope_ids.split(',').filter(|p|!p.trim().is_empty()).count();
                                                let response=ui.add_enabled(library_filter_toggle_allowed(restricted,checked,root_count,id_count),egui::Checkbox::new(&mut checked,root));
                                                if response.changed(){
                                                    self.media_scope_all=false;
                                                    let mut values:Vec<String>=self.media_scope_roots.lines().filter(|p|!same_media_path(p.trim(),root)).map(str::to_owned).collect();
                                                    if checked{values.push(root.clone());}
                                                    values.sort();self.media_scope_roots=values.join("\n");changed=true;
                                                }
                                                response.context_menu(|ui|{if ui.button("Copy remote root").clicked(){ui.ctx().copy_text(root.clone());ui.close_menu();}});
                                            }else{ui.label("Other / unadvertised root");}
                                        }
                                        LibraryTreeRow::Parent(index)=>{
                                            let item=&library.parents[index];let id=item.id.to_string();
                                            ui.add_space(20.);
                                            if ui.small_button(if self.media_parent_collapsed.contains(&item.id){">"}else{"v"}).clicked(){if !self.media_parent_collapsed.remove(&item.id){self.media_parent_collapsed.insert(item.id);}rebuild=true;}
                                            let mut checked=self.media_scope_ids.split(',').any(|v|v.trim()==id);
                                            let root_count=self.media_scope_roots.lines().filter(|p|!p.trim().is_empty()).count();
                                            let id_count=self.media_scope_ids.split(',').filter(|p|!p.trim().is_empty()).count();
                                            let response=ui.add_enabled(library_filter_toggle_allowed(restricted,checked,id_count,root_count),egui::Checkbox::new(&mut checked,&item.title));
                                            if response.changed(){
                                                self.media_scope_all=false;
                                                let mut values:Vec<String>=self.media_scope_ids.split(',').map(str::trim).filter(|v|!v.is_empty()&&*v!=id.as_str()).map(str::to_owned).collect();
                                                if checked{values.push(id);}
                                                self.media_scope_ids=values.join(", ");changed=true;
                                            }
                                            response.context_menu(|ui|{
                                                if ui.button("Copy library title").clicked(){ui.ctx().copy_text(item.title.clone());ui.close_menu();}
                                                if ui.button("Copy library ID").clicked(){ui.ctx().copy_text(item.id.to_string());ui.close_menu();}
                                                if ui.add_enabled(item.path.is_some(),egui::Button::new("Copy library path")).clicked(){ui.ctx().copy_text(item.path.clone().unwrap_or_default());ui.close_menu();}
                                            });
                                        }
                                        LibraryTreeRow::Path{parent,row,depth}=>{
                                            let (path,directory)=&self.media_parent_trees[&parent][row];
                                            ui.add_space((40+depth.min(24)*16) as f32);
                                            if *directory{
                                                if ui.small_button(if self.media_tree_collapsed.contains(path){">"}else{"v"}).clicked(){if !self.media_tree_collapsed.remove(path){self.media_tree_collapsed.insert(path.clone());}rebuild=true;}
                                            }else{ui.add_space(20.);}
                                            let checked=self.media_scope_paths.iter().any(|p|same_media_path(p,path));
                                            let inherited=self.media_scope_paths.iter().any(|p|!same_media_path(p,path)&&disc_archive::media::path_within(path,p).unwrap_or(false));
                                            let partial=self.media_scope_paths.iter().chain(self.media_scope_excluded.iter()).any(|p|!same_media_path(p,path)&&disc_archive::media::path_within(p,path).unwrap_or(false));
                                            let within=(!self.media_scope_roots.is_empty()||!self.media_scope_ids.is_empty())&&(self.media_scope_roots.is_empty()||self.media_scope_roots.lines().any(|root|disc_archive::media::path_within(path,root).unwrap_or(false)));
                                            let mut effective=media_rule_selected(path,&self.media_scope_paths,&self.media_scope_excluded);
                                            let name=path.rsplit('/').next().unwrap_or(path);
                                            let response=ui.add_enabled(within&&(checked||inherited||self.media_scope_paths.len()<256)&&self.media_scope_excluded.len()<256,egui::Checkbox::new(&mut effective,if partial{format!("{name} (partial)")}else{name.to_owned()}));
                                            if response.changed(){
                                                self.media_scope_all=false;
                                                self.media_scope_paths.retain(|p|!disc_archive::media::path_within(p,path).unwrap_or(false));
                                                self.media_scope_excluded.retain(|p|!disc_archive::media::path_within(p,path).unwrap_or(false));
                                                let parent_selected=media_rule_selected(path,&self.media_scope_paths,&self.media_scope_excluded);
                                                if effective&&!parent_selected{self.media_scope_paths.insert(path.clone());}
                                                if !effective&&parent_selected{self.media_scope_excluded.insert(path.clone());}
                                                self.media_scope_empty=self.media_scope_paths.is_empty();
                                            }
                                            response.context_menu(|ui|{if ui.button("Copy media path").clicked(){ui.ctx().copy_text(path.clone());ui.close_menu();}});
                                        }
                                    }
                                }));
                            }
                        });
                        if changed{
                            self.media_parent_trees.clear();self.media_parent_collapsed.clear();self.media_tree_collapsed.clear();self.media_owner_path_collapsed.clear();rebuild=true;
                        }
                        if rebuild{self.rebuild_media_tree();}
                    }else{ui.label("Discover libraries for this saved connection first.");}
                    ui.label(format!("{} included / {} excluded paths",self.media_scope_paths.len(),self.media_scope_excluded.len()));
                    if self.media_scope_empty{ui.strong("No paths selected. Select a path or explicitly clear the restriction to use whole libraries.");}
                    if self.media_scope_all{ui.weak("All libraries selected. Choose an explicit root or library before narrowing to paths.");}
                    ui.label(format!("{} roots / {} library IDs selected",self.media_scope_roots.lines().count(),self.media_scope_ids.split(',').filter(|v|!v.trim().is_empty()).count()));
                    }
                    ui.horizontal(|ui|{
                        if ui.button("Save selection and close").clicked(){save_scope_request=true;}
                        if ui.button("Close (keep draft)").clicked(){self.media_scope_open=false;}
                    });
                });
                if !open{self.media_scope_open=false;}
            }
            if before.0!=self.media_service||before.1!=self.media_instance||before.2!=self.media_url{self.media_library=None;}
            if before!=(self.media_service,self.media_instance.clone(),self.media_url.clone(),self.media_mappings.clone(),self.media_scope_all,self.media_scope_roots.clone(),self.media_scope_ids.clone(),self.media_scope_paths.clone(),self.media_scope_excluded.clone(),self.media_scope_empty,self.media_hierarchy.clone()){self.media_http=false;self.media_delete=false;self.media_remove_confirm=false;self.media_ack_confirm=false;self.media_apply_confirm=false;self.media_proposal=None;self.media_match=None;self.media_version_review=None;self.media_version_proposal=None;self.media_version_confirm=false;self.media_selected.clear();self.media_result_status.clear();}
            let draft=(||->anyhow::Result<ConnectionSettings>{
                let mut mappings=Vec::new();
                for (remote,local) in &self.media_mappings{
                    if remote.trim().is_empty()&&local.trim().is_empty(){continue;}
                    if remote.trim().is_empty()||local.trim().is_empty(){anyhow::bail!("Complete both mapping fields");}
                    mappings.push(Mapping{remote_root:remote.trim().into(),local_root:PathBuf::from(local.trim())});
                }
                let scope=if let Some(rules)=&self.media_hierarchy{rules.scope()}else if self.media_scope_all{disc_archive::media::Scope::All}else{
                    let roots=self.media_scope_roots.lines().map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect();
                    let mut parent_ids=self.media_scope_ids.split(',').map(str::trim).filter(|s|!s.is_empty()).map(str::parse::<u64>).collect::<Result<Vec<_>,_>>()?;
                    parent_ids.sort_unstable();
                    if self.media_scope_paths.is_empty(){disc_archive::media::Scope::Selected{roots,parent_ids}}else if self.media_scope_excluded.is_empty(){disc_archive::media::Scope::Paths{roots,parent_ids,paths:self.media_scope_paths.iter().cloned().collect()}}else{disc_archive::media::Scope::PathRules{roots,parent_ids,paths:self.media_scope_paths.iter().cloned().collect(),excluded:self.media_scope_excluded.iter().cloned().collect()}}
                };
                let settings=ConnectionSettings{instance:self.media_instance.trim().into(),service:self.media_service,base_url:self.media_url.trim().into(),mappings,scope};
                let mut connection=settings.clone();connection.scope=disc_archive::media::Scope::All;
                connection.validate()?;Ok(settings)
            })();
            if self.media_config_open{editable_field(ui,&mut self.media_preview,"Test remote media path");}
            if let Ok(settings)=&draft{
                if self.media_config_open&&!self.media_preview.is_empty(){ui.label(settings.map_path(&self.media_preview).map(|p|format!("Mapped: {}",p.display())).unwrap_or_else(|e|format!("Mapping: {e}")));}
                let existing=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&settings.instance)).cloned();
                let same_endpoint=existing.as_ref().is_some_and(|c|c.instance==settings.instance&&c.service==settings.service&&c.base_url==settings.base_url);
                let same_connection=same_endpoint&&existing.as_ref().is_some_and(|c|c.mappings==settings.mappings);
                if self.media_config_open{
                ui.horizontal_wrapped(|ui|{
                    if ui.add_enabled(same_connection&&self.worker.is_none(),egui::Button::new("Save to service profile library")).clicked(){
                        match local_service_profile_library(true){
                            Ok(dir)=>{if let Some(path)=rfd::FileDialog::new().set_directory(dir).set_file_name(format!("{}-{}.json",settings.instance,settings.service.label())).add_filter("Service profile",&["json"]).save_file(){
                                let profile=disc_archive::media::ServiceProfile::from_connection(settings);
                                self.spawn_named(ui.ctx(),"Saving reusable service profile",move||{profile.save_new(&path)?;Ok(Work::Exported("Service profile saved (no credentials, scope or HTTP authorization)".into()))});
                            }},
                            Err(e)=>{self.status=format!("Service profile library unavailable: {e}");self.status_error=true;}
                        }
                    }
                    if ui.add_enabled(same_connection&&self.worker.is_none(),egui::Button::new("Export portable service profile")).clicked(){
                        if let Some(path)=rfd::FileDialog::new().set_file_name("media-service.json").add_filter("Service profile",&["json"]).save_file(){
                            let profile=disc_archive::media::ServiceProfile::from_connection(settings);
                            self.spawn_named(ui.ctx(),"Saving reusable service profile",move||{profile.save_new(&path)?;Ok(Work::Exported("Service profile saved (no credentials, scope or HTTP authorization)".into()))});
                        }
                    }
                });
                if ui.button("Save connection settings").clicked(){
                    let mut connection=settings.clone();
                    connection.scope=if same_endpoint{existing.as_ref().unwrap().scope.clone()}else{disc_archive::media::Scope::All};
                    self.media_connections.retain(|c|!c.instance.eq_ignore_ascii_case(&settings.instance));
                    self.media_http_trust.retain(|t|!t.instance.eq_ignore_ascii_case(&settings.instance)||t.matches(&connection));
                    self.media_connections.push(connection);self.global_selection_dirty=false;self.dirty=true;self.media_http=false;self.media_delete=false;self.media_result_stale=true;
                }
                }
                let cached_scope_pending=self.cached_scope_pending(&settings.instance);
                let valid_scope=!self.media_scope_empty&&settings.validate().is_ok()&&!cached_scope_pending&&!self.global_selection_dirty;
                if cached_scope_pending{ui.weak("Apply or discard the cached Library scope before saving a detailed selection.");}
                if !self.media_config_open&&!valid_scope{ui.label("Choose at least one library or root, or explicitly select All libraries.");}
                if (!self.media_config_open&&ui.add_enabled(same_connection&&valid_scope&&existing.as_ref().is_some_and(|c|c.scope!=settings.scope),egui::Button::new("Save media selection")).clicked())||save_scope_request&&same_connection&&valid_scope{
                    self.media_connections.retain(|c|!c.instance.eq_ignore_ascii_case(&settings.instance));
                    self.media_connections.push(settings.clone());self.inline_cache.remove(&settings.instance.to_ascii_lowercase());self.load_scope_draft(&settings.scope);self.dirty=true;self.media_result_stale=true;if save_scope_request{self.media_scope_open=false;}
                }
                if save_scope_request&&(!same_connection||!valid_scope){self.status="Save a valid service and select a valid scope first".into();self.status_error=true;}
                let mut trusted=self.media_http_trust.iter().any(|t|t.matches(settings));
                if self.media_config_open&&settings.base_url.starts_with("http://")&&ui.add_enabled(same_connection,egui::Checkbox::new(&mut trusted,"Trust this saved HTTP endpoint (API key travels in clear text)")).changed(){
                    self.media_http_trust.retain(|t|!t.instance.eq_ignore_ascii_case(&settings.instance));
                    if trusted{self.media_http_trust.push(disc_archive::media::HttpTrust::for_connection(settings));}
                    self.dirty=true;
                }
                let saved=!self.dirty&&self.project_path.is_some()&&self.project_revision.is_some()&&self.media_connections.contains(settings)&&valid_scope;
                if !saved{ui.label("Save pending connection or media selection changes before reviewing. Project changes save automatically.");}
                let connection_saved=!self.dirty&&self.project_path.is_some()&&self.project_revision.is_some()&&same_connection;
                let service_settings=existing.as_ref().filter(|_|same_connection).unwrap_or(settings);
                if discover_request{
                    if connection_saved&&media_action_allowed(service_settings,MediaAction::Discover,trusted,false){self.run_media_action(ui.ctx(),service_settings.clone(),MediaAction::Discover);}
                    else{self.status="Save the connection and HTTP authorization before discovering libraries".into();self.status_error=true;}
                }
                if let Some(id)=branch_request{
                    if connection_saved&&media_action_allowed(service_settings,MediaAction::Discover,trusted,false){self.browse_media_paths(ui.ctx(),service_settings.clone(),settings.clone(),Some(id));}
                    else{self.status="Save the project and authorize the endpoint before loading a branch".into();self.status_error=true;}
                }
                if browse_request{
                    if connection_saved&&media_action_allowed(service_settings,MediaAction::Discover,trusted,false){
                        let mut browse=settings.clone();if self.media_hierarchy.is_some(){browse.scope=disc_archive::media::Scope::All;}
                        if browse.validate().is_ok(){self.browse_media_paths(ui.ctx(),service_settings.clone(),browse,None);}
                    }
                    else{self.status="Save the endpoint and HTTP authorization; select a valid library scope before browsing".into();self.status_error=true;}
                }
                if self.media_config_open{
                    ui.add_enabled_ui(connection_saved,|ui|{
                        if settings.base_url.starts_with("http://")&&!trusted{ui.label("Save HTTP trust for this endpoint to enable network operations.");}
                        ui.horizontal_wrapped(|ui|{
                            if ui.button("Enter / replace API key").clicked(){self.run_media_action(ui.ctx(),service_settings.clone(),MediaAction::Store);}
                            if ui.add_enabled(media_action_allowed(settings,MediaAction::Test,trusted,false),egui::Button::new("Test connection")).clicked(){self.run_media_action(ui.ctx(),service_settings.clone(),MediaAction::Test);}
                        });
                        ui.collapsing("Remove credentials or project connection",|ui|{
                            ui.checkbox(&mut self.media_delete,"Confirm removal of stored key");
                            if ui.add_enabled(self.media_delete,egui::Button::new("Remove API key")).clicked(){self.run_media_action(ui.ctx(),service_settings.clone(),MediaAction::Delete);}
                            ui.checkbox(&mut self.media_remove_confirm,"Confirm removal of this project's saved connection (history retained)");
                            if ui.add_enabled(self.media_remove_confirm,egui::Button::new("Remove saved connection")).clicked(){remove_request=Some(service_settings.instance.clone());}
                        });
                    });
                }else{
                    ui.strong(format!("{} | {}",settings.service.label(),settings.instance));
                    ui.label(if let Some(rules)=&self.media_hierarchy{if rules.all&&rules.uniform(){"Media selection: entire service".into()}else{format!("Media selection: {} root, {} item, {} file/folder rules",rules.roots.len(),rules.parents.len(),rules.paths.values().map(|v|v.len()).sum::<usize>())}}else if self.media_scope_all{"Media selection: all libraries".into()}else{format!("Media selection: {} roots, {} library IDs, {} included paths, {} excluded paths",self.media_scope_roots.lines().filter(|v|!v.trim().is_empty()).count(),self.media_scope_ids.split(',').filter(|v|!v.trim().is_empty()).count(),self.media_scope_paths.len(),self.media_scope_excluded.len())});
                    ui.horizontal_wrapped(|ui|{
                        if ui.add_enabled(saved,egui::Button::new("Open last saved inventory (offline)")).clicked(){self.run_media_action(ui.ctx(),settings.clone(),MediaAction::Load);}
                        if ui.add_enabled(connection_saved,egui::Button::new("Select media")).clicked(){self.media_scope_open=true;}
                        if ui.add_enabled(saved&&media_action_allowed(settings,MediaAction::Review,trusted,false),egui::Button::new("Check for media changes")).clicked(){self.run_media_action(ui.ctx(),settings.clone(),MediaAction::Review);}
                    });
                    if settings.base_url.starts_with("http://")&&!trusted{ui.weak("Offline inventory is available without HTTP trust. Configure explicit trust in Service setup before connecting.");}
                    ui.weak("Opening saved inventory is offline. Checking changes is explicit and does not change archive assignments.");
                }
                if !self.media_result_status.is_empty(){ui.label(&self.media_result_status);}
                if !self.media_config_open{if let Some(snapshot)=&self.media_result{
                    if &snapshot.settings==settings{
                        let review=&snapshot.review;
                        use disc_archive::media_api::FileState;
                        ui.label(if self.media_result_stale{"Previous complete observation (stale). Archive plan unchanged."}else{"Saved complete API observation, not a live or verified archive assertion. Archive plan unchanged."});
                        ui.label(format!("Observed UTC epoch milliseconds: {}",snapshot.observed_utc_ms));
                        if snapshot.previous_id.is_none(){ui.label("Initial baseline for these settings; no additions inferred.");}
                        else{
                            use disc_archive::media_inventory::Kind;
                            let counts=[Kind::AddedCandidate,Kind::PossibleUpgrade,Kind::PossibleRename,Kind::MissingObservation,Kind::IdentityConflict,Kind::AvailabilityChanged].map(|kind|snapshot.changes.iter().filter(|v|v.kind==kind).count());
                            ui.label(format!("Candidates {} | Possible upgrades {} | Possible renames {} | Missing observations {} | Conflicts {} | Availability changes {} | Same metadata {}",counts[0],counts[1],counts[2],counts[3],counts[4],counts[5],snapshot.unchanged_metadata));
                            ui.label(format!("Local metadata changes {}",snapshot.changes.iter().filter(|v|v.kind==Kind::LocalMetadataChanged).count()));
                        }
                        ui.collapsing(format!("Unresolved change history ({} events; no automatic action)",self.media_unresolved.len()),|ui|{
                            ui.checkbox(&mut self.media_ack_confirm,"Confirm acknowledgement only (not an archive declaration)");
                            if ui.checkbox(&mut self.media_show_ack,"Show acknowledged events for reversal").changed(){self.media_change_page=0;}
                            let visible=if self.media_show_ack{&self.media_history}else{&self.media_unresolved};
                            let (page,last,_)=disc_archive::media_inventory::page_bounds(visible.len(),self.media_change_page);
                            self.media_change_page=page;
                            ui.horizontal(|ui|{
                                if ui.add_enabled(page>0,egui::Button::new("Previous changes")).clicked(){self.media_change_page-=1;}
                                ui.label(format!("Page {} of {}",self.media_change_page+1,last+1));
                                if ui.add_enabled(page<last,egui::Button::new("Next changes")).clicked(){self.media_change_page+=1;}
                            });
                            for pending in visible.iter().skip(self.media_change_page*100).take(100){
                                let d=&pending.change;
                                ui.label(format!("Observation {} | {:?}: {} -> {}",pending.observation_id,d.kind,d.before_path.as_deref().unwrap_or("-"),d.after_path.as_deref().unwrap_or("-")));
                                if d.kind==disc_archive::media_inventory::Kind::MissingObservation{
                                    if let (Some(file_id),Some(observation_id))=(d.before_id,self.media_observation_id){
                                        if !review.files.iter().any(|f|f.file_id==file_id)&&ui.add_enabled(saved&&!self.media_result_stale,egui::Button::new("Review missing media (no deletion)")).clicked(){
                                            version_request=Some((disc_archive::media_append::Selection{settings:settings.clone(),observation_id,file_id},false));
                                        }
                                    }
                                }
                                let ack=self.media_unresolved.contains(pending);
                                if ui.add_enabled(saved&&!self.media_result_stale&&self.media_ack_confirm,egui::Button::new(if ack{"Acknowledge this event"}else{"Reverse acknowledgement"})).clicked(){ack_request=Some((settings.clone(),pending.clone(),ack));}
                            }
                        });
                        ui.collapsing(format!("Acknowledgement audit ({} recorded actions)",self.media_audit.len()),|ui|{
                            let (page,last,_)=disc_archive::media_inventory::page_bounds(self.media_audit.len(),self.media_audit_page);self.media_audit_page=page;
                            ui.horizontal(|ui|{
                                if ui.add_enabled(page>0,egui::Button::new("Previous audit")).clicked(){self.media_audit_page-=1;}
                                ui.label(format!("Page {} of {}",self.media_audit_page+1,last+1));
                                if ui.add_enabled(page<last,egui::Button::new("Next audit")).clicked(){self.media_audit_page+=1;}
                            });
                            for a in self.media_audit.iter().skip(self.media_audit_page*100).take(100){ui.label(format!("#{} | UTC ms {} | observation {} | {} | revision {}",a.sequence,a.utc_ms,a.observation_id,if a.acknowledged{"Acknowledged"}else{"Reversed"},a.revision));ui.label(format!("{:?} | file IDs {:?} -> {:?}",a.kind,a.before_id,a.after_id));}
                        });
                        if let Some(proposal)=&self.media_version_proposal{
                            if proposal.selection.settings==*settings{
                                ui.label(format!("{}: {} -> {}",if proposal.relocate{"Pending source relocation"}else{"Append new version"},proposal.prior.archive,proposal.next.archive));
                                ui.label(proposal.next.source.display().to_string());
                                ui.checkbox(&mut self.media_version_confirm,"Confirm this reviewed version change");
                                if ui.add_enabled(saved&&self.saved_revision_change_allowed()&&!self.media_result_stale&&self.media_version_confirm,egui::Button::new("Apply reviewed version change")).clicked(){version_apply=Some(proposal.clone());}
                            }
                        }
                        if let Some(v)=&self.media_version_review{
                            ui.label(format!("Version review: {:?}, file {} | SHA-256 {}",v.state,v.file_id,v.sha256));
                            for name in &v.prior_archives{ui.label(name);}
                            if matches!(v.state,disc_archive::media_append::VersionState::RelocatedContent|disc_archive::media_append::VersionState::ChangedContent){
                                if let Some(id)=self.media_observation_id{
                                    if ui.add_enabled(saved&&!self.media_result_stale,egui::Button::new("Propose version change")).clicked(){version_propose=Some(disc_archive::media_append::Selection{settings:settings.clone(),observation_id:id,file_id:v.file_id});}
                                }
                            }
                            if v.state==disc_archive::media_append::VersionState::LegacyAssociation{
                                if let Some(id)=self.media_observation_id{
                                    if ui.add_enabled(saved&&!self.media_result_stale,egui::Button::new("Bind reviewed legacy association (current evidence only)")).clicked(){
                                        version_request=Some((disc_archive::media_append::Selection{settings:settings.clone(),observation_id:id,file_id:v.file_id},true));
                                    }
                                }
                            }
                        }
                        if let Some(m)=&self.media_match{
                            ui.label(format!("Last selected checksum review (file ID {}): {} verified readback matches; {} owner declarations; {} imported declarations",m.file_id,m.confirmed_readbacks,m.owner_declarations,m.imported_declarations));
                            ui.label(format!("Folder overlap: {} | Other mapping overlap: {} | Planned overlap: {} | Same path alias: {} | Unresolved roots: {}",m.folder_overlap,m.other_mapping_overlap,m.planned_overlap,m.same_snapshot_alias,m.unresolved_roots));
                            ui.label("Checksum evidence stored locally; no file is automatically excluded or assigned.");
                        }
                        let states=[FileState::Ready,FileState::Unmapped,FileState::Unavailable,FileState::SizeMismatch,FileState::Unsafe];
                        let counts=states.map(|state|review.files.iter().filter(|f|f.state==state).count());
                        ui.label(format!("Ready {} | Unmapped {} | Unavailable {} | Size mismatch {} | Unsafe {}",counts[0],counts[1],counts[2],counts[3],counts[4]));
                        if editable_field(ui,&mut self.media_result_filter,"Filter remote paths"){self.media_result_page=0;}
                        let term=self.media_result_filter.to_lowercase();
                        let matches:Vec<_>=review.files.iter().filter(|f|term.is_empty()||f.remote_path.to_lowercase().contains(&term)).collect();
                        ui.label(format!("{} matching files",matches.len()));
                        ui.horizontal_wrapped(|ui|{
                            ui.label(format!("{} files selected (max {})",self.media_selected.len(),disc_archive::media_append::MAX_BATCH));
                            let ready_ids:Vec<_>=matches.iter().filter(|f|f.state==FileState::Ready&&f.modified.is_some()).map(|f|f.file_id).collect();
                            let combined=self.media_selected.iter().copied().chain(ready_ids.iter().copied()).collect::<std::collections::BTreeSet<_>>();
                            if ui.add_enabled(saved&&!self.media_result_stale&&!ready_ids.is_empty()&&combined.len()<=disc_archive::media_append::MAX_BATCH,egui::Button::new("Select all matching ready files")).clicked(){self.media_selected=combined;self.media_proposal=None;self.media_apply_confirm=false;}
                            if combined_count_exceeds(&self.media_selected,&ready_ids,disc_archive::media_append::MAX_BATCH){ui.weak("Narrow the filter to select within the reviewed batch limit; no silent truncation.");}
                            if ui.button("Clear media selection").clicked(){self.media_selected.clear();self.media_proposal=None;self.media_apply_confirm=false;}
                            if ui.add_enabled(saved&&!self.media_result_stale&&!self.media_selected.is_empty(),egui::Button::new("Add selected to cross-instance batch")).clicked(){
                                if let Some(id)=self.media_observation_id{
                                    match disc_archive::media_append::merge_selection_queue(&self.media_queue,&settings,id,&self.media_selected){
                                        Ok(next)=>{self.media_queue=next;self.media_proposal=None;self.media_apply_confirm=false;self.status=format!("{} files queued for explicit review",self.media_queue.len());self.status_error=false;}
                                        Err(e)=>{self.status=e.to_string();self.status_error=true;}
                                    }
                                }
                            }
                            if ui.add_enabled(saved&&!self.media_result_stale&&!self.media_selected.is_empty()&&self.burn_requests.is_empty(),egui::Button::new("Checksum selected files and propose batch")).clicked(){
                                propose_request=Some((settings.clone(),self.media_selected.iter().copied().collect(),true));
                            }
                        });
                        ui.separator();
                        ui.weak("Select | Status | Size | File name (right-click for details and individual actions)");
                        egui::ScrollArea::vertical().id_salt(("media_inventory_table",self.media_observation_id,&term)).max_height(360.).show_rows(ui,24.,matches.len(),|ui,range|{
                        for index in range{
                            let f=matches[index];
                            ui.push_id(f.file_id,|ui|{
                                let mut selected=self.media_selected.contains(&f.file_id);
                                let can_select=saved&&!self.media_result_stale&&f.state==FileState::Ready&&f.modified.is_some()&&(selected||self.media_selected.len()<disc_archive::media_append::MAX_BATCH);
                                let name=f.remote_path.rsplit(|c|c=='/'||c=='\\').next().unwrap_or(&f.remote_path);
                                let response=ui.horizontal(|ui|{
                                    if ui.add_enabled(can_select,egui::Checkbox::without_text(&mut selected)).changed(){
                                        if selected{self.media_selected.insert(f.file_id);}else{self.media_selected.remove(&f.file_id);}
                                        self.media_proposal=None;self.media_apply_confirm=false;
                                    }
                                    ui.add_sized([105.,20.],egui::Label::new(format!("{:?}",f.state)).truncate());
                                    ui.add_sized([82.,20.],egui::Label::new(format!("{:.2} MB",f.bytes as f64/1e6)));
                                    ui.add(egui::Label::new(name).truncate())
                                }).inner.on_hover_text(format!("Remote: {}\nLocal: {}\n{} bytes",f.remote_path,f.local_path.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"Unmapped".into()),f.bytes));
                                response.context_menu(|ui|{
                                    if ui.button("Copy remote path").clicked(){ui.ctx().copy_text(f.remote_path.clone());ui.close_menu();}
                                    if let Some(local)=&f.local_path{if ui.button("Copy local path").clicked(){ui.ctx().copy_text(local.display().to_string());ui.close_menu();}}
                                    if ui.add_enabled(saved&&!self.media_result_stale&&f.state==FileState::Ready&&f.modified.is_some(),egui::Button::new("Check archive evidence (SHA-256)")).clicked(){checksum_request=Some((settings.clone(),f.file_id));ui.close_menu();}
                                    if let Some(id)=self.media_observation_id{
                                        if ui.add_enabled(saved&&!self.media_result_stale,egui::Button::new("Review version / legacy provenance")).clicked(){version_request=Some((disc_archive::media_append::Selection{settings:settings.clone(),observation_id:id,file_id:f.file_id},false));ui.close_menu();}
                                    }
                                    if ui.add_enabled(saved&&!self.media_result_stale&&self.burn_requests.is_empty()&&f.state==FileState::Ready,egui::Button::new("Propose from saved checksum review")).clicked(){propose_request=Some((settings.clone(),vec![f.file_id],false));ui.close_menu();}
                                });
                            });
                        }
                        });
                    }
                }
                }
            }else if !self.media_instance.is_empty()||self.media_config_open{ui.label("Enter a valid instance ID, URL and absolute path mappings in Service setup.");}
            if audit_request{
                if let (Some(path),Some(rev))=(self.project_path.clone(),self.project_revision.clone()){
                    self.spawn_media_review(ui.ctx(),"Read project acknowledgement audit",move||{
                        let rows=disc_archive::media_inventory::project_audit(&path,&rev)?;
                        // Audit does not need a connection; use a harmless placeholder solely for the UI result envelope.
                        Ok(Work::MediaResult(disc_archive::media::ConnectionSettings{instance:String::new(),service:Service::Sonarr,base_url:String::new(),scope:disc_archive::media::Scope::All,mappings:vec![]},Ok(MediaActionResult::ProjectAudit(rows))))
                    });
                }
            }else if let Some(proposal)=version_apply{
                if self.saved_revision_change_allowed()&&self.media_version_confirm&&!self.media_result_stale{
                    if let Some(path)=self.project_path.clone(){self.media_version_instance_reset();self.invalidate_burn_preview();
                        self.spawn_media_review(ui.ctx(),"Apply reviewed version change",move||{let revision=disc_archive::media_append::apply_version(&path,&proposal)?;reload_committed_project(path,revision)});
                    }
                }
            }else if let Some(s)=version_propose{self.propose_version_action(ui.ctx(),s);}
            else if queue_request{self.propose_media_queue(ui.ctx());}
            else if let Some((s,bind))=version_request{self.media_version_action(ui.ctx(),s,bind);}
            else if let Some((c,id))=checksum_request{self.review_media_checksum(ui.ctx(),c,id);}
            else if let Some((c,event,ack))=ack_request{self.acknowledge_media(ui.ctx(),c,event,ack);}
            else if let Some((c,ids,review))=propose_request{self.propose_media(ui.ctx(),c,ids,review);}
            else if apply_request{
                self.start_confirmed_media_append(ui.ctx());
            }
            if let Some(instance)=remove_request.filter(|_|!self.provider_scope_drafts_pending()){
                self.media_connections.retain(|c|c.instance!=instance);self.media_http_trust.retain(|t|t.instance!=instance);
                self.select_saved_media(ConnectionSettings{instance:String::new(),service:Service::Sonarr,base_url:String::new(),mappings:vec![],scope:disc_archive::media::Scope::All});
                self.dirty=true;self.global_selection_dirty=false;self.media_config_open=false;self.media_result_status="Settings removed; stored credentials and prior observations retained.".into();
                self.status=self.media_result_status.clone();
            }
        });
    }
    fn registry_base()->anyhow::Result<PathBuf>{
        #[cfg(windows)]{disc_archive::media::machine::base()}
        #[cfg(not(windows))]{anyhow::bail!("Machine media storage requires Windows")}
    }
    fn load_machine_registry()->anyhow::Result<disc_archive::media::ServiceRegistry>{
        #[cfg(windows)]{disc_archive::media::ServiceRegistry::load_machine()}
        #[cfg(not(windows))]{anyhow::bail!("Machine media storage requires Windows")}
    }
    fn registry_reload_allowed(&self)->bool{
        provider_registry_reload_allowed(self.worker.is_some(),!self.burn_requests.is_empty(),self.global_selection_dirty,self.provider_scope_drafts_pending())
    }
    fn stage_legacy_review(&mut self,review:disc_archive::media::LegacyMigrationReview){
        let rows=legacy_review_rows(&review);
        self.legacy_review=None;
        self.legacy_review_scroll_reset=false;
        if rows.is_empty(){
            self.status="No new legacy profiles to import.".into();
        }else{
            self.legacy_review=Some((review,rows));
            self.legacy_review_scroll_reset=true;
            self.status="Review proposed migration; nothing has been saved.".into();
        }
    }
    fn cancel_legacy_review(&mut self){
        self.legacy_review_scroll_reset=false;
        if self.legacy_review.take().is_some(){
            self.status="Migration review discarded; nothing saved.".into();
            self.status_error=false;
        }
    }
    fn reload_global_registry(&mut self){
        // Enforce at the action boundary as well as in Library and Settings.
        // Even an implicit initial-load path must not discard project drafts.
        if !self.registry_reload_allowed(){
            self.status="Finish pending work and apply or discard provider drafts before reloading configured services.".into();self.status_error=true;return;
        }
        self.cancel_legacy_review();
        self.global_registry_attempted=true;
        match Self::load_machine_registry(){
            Ok(registry)=>{self.global_registry=Some(registry);self.reset_provider_membership();}
            Err(e)=>{self.global_registry=None;self.status=format!("Service registry unavailable: {e}");self.status_error=true;}
        }
    }
    fn stash_inline_tree(&mut self){
        let Some(id)=self.library_inline_id.take() else{return;};
        let Some(saved)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)).cloned()else{return;};
        let cache=InlineTree{saved,rules:self.media_hierarchy.take(),library:self.media_library.take(),groups:std::mem::take(&mut self.media_library_groups),
            trees:std::mem::take(&mut self.media_parent_trees),roots:std::mem::take(&mut self.media_library_collapsed),parents:std::mem::take(&mut self.media_parent_collapsed),
            paths:std::mem::take(&mut self.media_owner_path_collapsed),rows:std::mem::take(&mut self.media_unified_rows),status:std::mem::take(&mut self.media_result_status)};
        self.load_scope_draft(&cache.saved.scope);
        self.inline_cache.insert(id,cache);
    }
    fn activate_inline_tree(&mut self,saved:disc_archive::media::ConnectionSettings){
        let id=saved.instance.to_ascii_lowercase();
        if self.library_inline_id.as_ref()==Some(&id)||self.worker.is_some()||!self.guard_detailed_scope_transition(){return;}
        self.stash_inline_tree();
        self.select_saved_media(saved.clone());
        self.media_config_open=false;
        self.library_inline_id=Some(id.clone());
        if let Some(cache)=self.inline_cache.remove(&id).filter(|c|c.saved==saved){
            self.media_hierarchy=cache.rules;self.media_library=cache.library;self.media_library_groups=cache.groups;
            self.media_parent_trees=cache.trees;self.media_library_collapsed=cache.roots;self.media_parent_collapsed=cache.parents;
            self.media_owner_path_collapsed=cache.paths;self.media_unified_rows=cache.rows;self.media_result_status=cache.status;
        }
    }
    // A legacy inspection is a navigation action, not permission to
    // replace or discard a hierarchy draft prepared in the same frame.
    fn inspect_inline_legacy_scope(&mut self,id:&str)->bool{
        if self.worker.is_some()||self.library_inline_id.as_deref()!=Some(id)||self.media_hierarchy.is_some(){return false;}
        self.stash_inline_tree();
        self.inline_expanded.remove(id);
        self.picker_focus=None;
        self.media_scope_open=true;self.media_config_open=false;self.tab=13;
        true
    }
    fn start_distinct_provider_draft(&mut self,entry:&disc_archive::media::RegisteredService)->anyhow::Result<()>{
        let mut draft=entry.connection()?;
        // Require explicit new identity, authorization and credential entry.
        // Do not alter the existing registry or project connection.
        draft.instance.clear();
        self.global_draft=Some(draft);self.global_edit_id=None;self.global_http=false;self.global_remove_confirm=false;
        self.settings_open=true;self.status="Enter a distinct provider ID, save the connection, enter its own API key and authorize HTTP only if needed. The historical provider is retained.".into();self.status_error=false;
        Ok(())
    }
    fn open_provider_mapping_editor(&mut self,saved:disc_archive::media::ConnectionSettings){
        use disc_archive::media::Scope;
        if !self.global_registry_attempted&&self.registry_reload_allowed(){self.reload_global_registry();}
        let Some(registry)=&self.global_registry else{self.status="Application service registry unavailable; reload settings before editing mappings.".into();self.status_error=true;return;};
        if let Some(entry)=registry.services.iter().find(|e|e.profile.instance.eq_ignore_ascii_case(&saved.instance)){
            match disc_archive::media::mapping_update(&saved,entry).and_then(|_|entry.connection()){
                Ok(c)=>{self.global_edit_id=Some(c.instance.clone());self.global_http=entry.http_trust.is_some();self.global_draft=Some(c);}
                Err(e)=>{self.status=format!("Cannot adopt a different endpoint: {e}");self.status_error=true;return;}
            }
        }else{
            let mut draft=saved;draft.scope=Scope::All;
            self.global_draft=Some(draft);self.global_edit_id=None;self.global_http=false;
        }
        self.global_remove_confirm=false;self.settings_open=true;
    }
    fn mapping_repair_ui(&mut self,ui:&mut egui::Ui){
        let Some((revision,saved,entry))=self.pending_mapping.clone() else{return;};
        let ready=!self.dirty&&!self.initial_source_drafts_pending()&&self.worker.is_none()&&self.burn_requests.is_empty()&&self.project_path.is_some()&&self.project_revision.as_ref()==Some(&revision)&&self.media_connections.contains(&saved);
        let endpoint=saved.base_url!=entry.profile.base_url;
        let endpoint_valid=!endpoint||disc_archive::media::endpoint_replacement(&saved,&entry).is_ok();
        let mut confirm=false;let mut cancel=false;
        egui::Window::new(if endpoint{"Review unused provider endpoint replacement"}else{"Review project path mapping update"}).id(egui::Id::new("mapping_repair")).resizable(true).show(ui.ctx(),|ui|{
            ui.strong(format!("{} | {}",saved.service.label(),saved.instance));
            if endpoint{
                ui.label(format!("Current endpoint: {}",saved.base_url));
                ui.label(format!("Reviewed endpoint: {}",entry.profile.base_url));
                ui.weak("Only an unused managed project without a plan or archive evidence can replace an endpoint. Any observation attempt protects the old identity. For historical providers, retain this connection and configure a different provider ID.");
                ui.weak("The new endpoint starts with the ENTIRE SERVICE selected, not the old API IDs or path rules. Refine the selection before checking. No old credential or HTTP trust transfers; only the exact reviewed application authorization is used.");
                if let Err(e)=disc_archive::media::endpoint_replacement(&saved,&entry){ui.colored_label(ui.visuals().warn_fg_color,e.to_string());}
            }else{ui.weak("Only the saved project path mappings change. The endpoint, project selection, HTTP authorization, existing archive assignments and historical observations are retained.");}
            egui::ScrollArea::vertical().id_salt("mapping_repair_comparison").max_height(270.).show(ui,|ui|{
                for (label,mappings) in [("Current project mappings",saved.mappings.as_slice()),("Reviewed application mappings",entry.profile.mappings.as_slice())]{
                    ui.strong(label);
                    if mappings.is_empty(){ui.label("No mappings");}
                    for mapping in mappings{
                        ui.label(format!("Server: {}",mapping.remote_root));
                        ui.label(format!("Local: {}",mapping.local_root.display()));
                    }
                    ui.separator();
                }
            });
            ui.weak("A new explicit source check is required. This does not contact the media server or rewrite archived file paths.");
            if !ready{ui.weak("Saved project or pending selection changed; cancel and reopen the review.");}
            ui.horizontal_wrapped(|ui|{
                confirm=ui.add_enabled(ready&&endpoint_valid,egui::Button::new(if endpoint{"Replace unused endpoint and select entire service"}else{"Confirm and save project mappings"})).clicked();
                cancel=ui.button("Cancel").clicked();
            });
        });
        if cancel{self.pending_mapping=None;}
        if confirm{
            self.pending_mapping=None;
            if let (Some(path),Ok(base))=(self.project_path.clone(),Self::registry_base()){
                self.spawn_named(ui.ctx(),if endpoint{"Replacing unused provider endpoint"}else{"Adopting project path mappings"},move||{
                    if endpoint{disc_archive::media::adopt_unused_endpoint(&path,&revision,&base,&saved,&entry)?;}
                    else{disc_archive::media::adopt_project_mappings(&path,&revision,&base,&saved,&entry)?;}
                    open_project_work(path)
                });
            }else{self.status="Application registry or project path unavailable.".into();self.status_error=true;}
        }
    }
    /// Describe the exact membership draft without cloning provider scopes.
    fn provider_membership_changes(&self)->Vec<(String,&'static str)>{
        let existing:std::collections::BTreeMap<_,_>=self.media_connections.iter().map(|c|(c.instance.to_ascii_lowercase(),c)).collect();
        let mut changes=Vec::new();
        for (id,c) in &existing{
            if !self.global_selected.contains(id){changes.push((id.clone(),"Remove from project"));}
            else if self.global_whole.contains(id)&&!c.scope.is_all(){changes.push((id.clone(),"Select entire service"));}
        }
        for id in &self.global_selected{
            if !existing.contains_key(id){changes.push((id.clone(),"Add entire service"));}
        }
        changes
    }
    // A detailed scope and an unapplied membership change cannot be
    // committed together. Explicitly discarding membership must preserve
    // the detailed editor, cached scopes, and the project snapshot.
    fn discard_conflicting_membership(&mut self)->bool{
        if self.worker.is_some()||!self.global_selection_dirty||!self.detailed_scope_draft_pending(){return false;}
        self.reset_provider_membership();
        self.status="Unapplied provider membership changes discarded; detailed selection retained.".into();self.status_error=false;
        true
    }
    fn reset_provider_membership(&mut self){
        self.global_selected=self.media_connections.iter().map(|c|c.instance.to_ascii_lowercase()).collect();
        self.global_whole=self.media_connections.iter().filter(|c|c.scope.is_all()).map(|c|c.instance.to_ascii_lowercase()).collect();
        self.global_selection_dirty=false;
    }
    fn revert_provider_membership(&mut self,id:&str){
        let normalized=id.to_ascii_lowercase();let id=normalized.as_str();
        if let Some(c)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(id)){
            self.global_selected.insert(id.to_owned());
            if c.scope.is_all(){self.global_whole.insert(id.to_owned());}else{self.global_whole.remove(id);}
        }else{self.global_selected.remove(id);self.global_whole.remove(id);}
        self.global_selection_dirty=!self.provider_membership_changes().is_empty();
    }
    fn apply_provider_membership(&mut self)->anyhow::Result<usize>{
        use disc_archive::media::{reconcile_services,ConnectionSettings,Scope,Service,ServiceRegistry};
        if self.worker.is_some()||!self.burn_requests.is_empty()||self.provider_scope_drafts_pending(){
            anyhow::bail!("Finish pending work and apply or discard provider scopes before changing membership");
        }
        let changes=self.provider_membership_changes().len();
        if changes==0{self.reset_provider_membership();return Ok(0);}
        self.stash_inline_tree();
        let mut protected:std::collections::BTreeSet<String>=self.media_provenance.iter().map(|v|v.settings.instance.to_ascii_lowercase()).collect();
        protected.extend(self.media_relocations.iter().map(|v|v.observed.settings.instance.to_ascii_lowercase()));
        if let Some(path)=&self.project_path{
            for c in &self.media_connections{
                let id=c.instance.to_ascii_lowercase();
                if !self.global_selected.contains(&id)&&disc_archive::media_inventory::has_instance_history(path,&id)?{protected.insert(id);}
            }
        }
        // A missing registry cannot supply a new service, but does not
        // prevent retaining or refining an existing project snapshot.
        let empty=ServiceRegistry::default();
        let registry=self.global_registry.as_ref().unwrap_or(&empty);
        let (connections,trust)=reconcile_services(&self.media_connections,&self.media_http_trust,registry,&self.global_selected,&self.global_whole,&protected)?;
        if connections!=self.media_connections||trust!=self.media_http_trust{
            let old_trust=&self.media_http_trust;
            self.inline_cache.retain(|_,cache|connections.contains(&cache.saved)&&trust.iter().any(|t|t.matches(&cache.saved))==old_trust.iter().any(|t|t.matches(&cache.saved)));
            self.inline_expanded.retain(|id|connections.iter().any(|c|c.instance.eq_ignore_ascii_case(id)));
            self.media_connections=connections;self.media_http_trust=trust;self.dirty=true;
            self.source_check=None;self.combined_hold=None;self.hold_exclude=None;self.hold_selected.clear();self.pending_mapping=None;self.physical_summary=None;self.scope_comparison=None;
            self.refresh_report=None;self.refresh_proposal=None;self.readiness=None;
            self.media_queue.clear();
            self.replace_media_selection(ConnectionSettings{instance:String::new(),service:Service::Sonarr,base_url:String::new(),mappings:vec![],scope:Scope::All});
        }
        self.reset_provider_membership();
        self.status=format!("Applied {changes} provider membership change(s) to project draft. Browse now; save before inventory review.");self.status_error=false;
        Ok(changes)
    }
    fn unified_source_tree_ui(&mut self,ui:&mut egui::Ui,ctx:&egui::Context){
        use disc_archive::media::Scope;
        if !self.global_registry_attempted&&self.registry_reload_allowed(){self.reload_global_registry();}
        if self.worker.is_none(){self.stash_inline_tree();}
        let mut providers=std::collections::BTreeMap::new();
        if let Some(registry)=&self.global_registry{for entry in &registry.services{providers.insert(entry.profile.instance.to_ascii_lowercase(),(entry.profile.service,entry.profile.instance.clone()));}}
        for c in &self.media_connections{providers.insert(c.instance.to_ascii_lowercase(),(c.service,c.instance.clone()));}
        if !self.global_selection_dirty{self.reset_provider_membership();}
        let scope_pending=self.provider_scope_drafts_pending();
        let membership_editable=self.worker.is_none()&&self.burn_requests.is_empty()&&!scope_pending;
        let cached_tree_editable=self.cached_tree_edits_allowed();
        let reload_allowed=self.registry_reload_allowed();
        let can_adopt=!self.dirty&&!self.initial_source_drafts_pending()&&self.worker.is_none()&&self.burn_requests.is_empty()&&self.project_revision.is_some()&&self.project_path.is_some();
        ui.horizontal_wrapped(|ui|{
            if ui.button("Configure services").clicked(){self.settings_open=true;}
            if ui.add_enabled(reload_allowed,egui::Button::new("Reload configured services")).on_hover_text("Finish pending work and apply or discard provider drafts before reloading configured services.").clicked(){self.reload_global_registry();}
            if ui.add_enabled(!scope_pending&&!self.global_selection_dirty,egui::Button::new("Detailed media observations")).clicked(){self.tab=13;}
        });
        if self.global_registry.is_none(){ui.weak("Global settings unavailable; existing project connections remain visible.");}
        if scope_pending{ui.weak("Review pending scopes together below. Membership changes require applied or discarded scopes.");}
        if self.detailed_scope_draft_pending(){ui.weak("Tree selection is temporarily read-only while detailed selection is pending. Resume or discard the detailed draft below.");}
        let mut spans=vec![];
        for network in [false,true]{
            spans.push(PickerSpan::LocalGroup(network));
            if !self.source_groups_collapsed.contains(&network){
                spans.push(PickerSpan::LocalRows(self.cached_local_picker(network)));
            }
        }
        spans.push(PickerSpan::Services);
        if self.global_provider_expanded{
            for id in providers.keys(){
                spans.push(PickerSpan::Provider(id.clone()));
                if self.inline_expanded.contains(id){
                    let n=if self.library_inline_id.as_ref()==Some(id){if self.media_hierarchy.is_some(){self.media_unified_rows.len()}else{0}}else{self.inline_cache.get(id).filter(|c|c.rules.is_some()).map(|c|c.rows.len()).unwrap_or(0)};
                    spans.push(PickerSpan::Media(id.clone(),n));
                }
            }
        }
        let count=spans.iter().map(PickerSpan::len).sum::<usize>();
        let mut request=None;let mut add=None;let mut remove=None;let mut rule_change=None;let mut group_change=None;
        let mut expand=None;let mut branch_request=None;
        let mut focus=None;
        egui::ScrollArea::vertical().id_salt("unified_source_tree").max_height(520.).auto_shrink([false,true]).show_rows(ui,26.,count,|ui,range|{
            for (span,visible) in picker_visible_spans(&spans,range){
                match &spans[span]{
                    PickerSpan::LocalGroup(network)=>{
                        let network=*network;let title=if network{"Network shares"}else{"Local files and folders / mapped drives"};
                        let (all,mixed,known)=source_group_state(&self.sources,&self.local_browser_roots,&self.source_selection,network);
                        let count=self.sources.iter().filter(|p|is_unc_source(p)==network).count();
                        ui.add_enabled_ui(self.plan.is_none(),|ui|{
                ui.push_id(("source_category",network),|ui|ui.horizontal(|ui|{ui.set_min_height(26.);
                    if ui.small_button(if self.source_groups_collapsed.contains(&network){">"}else{"v"}).clicked(){
                        if !self.source_groups_collapsed.remove(&network){self.source_groups_collapsed.insert(network);}
                    }
                    let mut checked=all;
                    let label=picker_label(ui,title,32.);let response=ui.add_enabled(known>0,egui::Checkbox::new(&mut checked,label).indeterminate(mixed));
                    if response.changed(){group_change=Some((network,checked));}
                    response.on_hover_text(format!("{title}: {count} selected / {known} known roots. Select only explicitly listed roots and their eligible descendants, including unloaded folders."));
                }));

                        });
                    }
                    PickerSpan::LocalRows(rows)=>{
                        ui.add_enabled_ui(self.plan.is_none(),|ui|{
                            for index in visible{
                                let (path,dir,depth)=&rows[index];
                    ui.push_id(path,|ui|ui.horizontal(|ui|{
                        ui.set_min_height(26.);ui.add_space((16.+((*depth).min(24)*16) as f32).min(ui.available_width()/3.));
                        if *dir&&*depth<64{
                            let expanded=self.local_browser_open.contains(path);
                            if ui.add_enabled(self.worker.is_none(),egui::Button::new(if expanded{"v"}else{">"}).small()).on_hover_text("Inspect directory or file; no archive scan").clicked(){
                                if expanded{self.local_browser_open.remove(path);self.invalidate_local_picker();}
                                else if self.local_browser_cache.contains_key(path){self.local_browser_open.insert(path.clone());self.invalidate_local_picker();}
                                else{request=Some(path.clone());}
                            }
                        }else{ui.add_space(20.);}
                        let root=self.sources.iter().filter(|p|path.starts_with(p)).min_by_key(|p|p.components().count());
                        let exact=self.sources.contains(path);
                        let inherited=root.is_some_and(|p|p!=path);
                        let (effective,partial)=if let Some(root)=root{
                            let rel=path.strip_prefix(root).unwrap_or(Path::new(""));
                            (disc_archive::refresh::source_selected(root,rel,&self.source_selection),disc_archive::refresh::source_partial(root,rel,&self.source_selection))
                        }else{(false,self.sources.iter().any(|p|p!=path&&p.starts_with(path)))};
                        let mut checked=effective&&!partial;
                        let name=if *depth==0{path.display().to_string()}else{path.file_name().map(|v|v.to_string_lossy().into_owned()).unwrap_or_else(||path.display().to_string())};
                        let label=picker_label(ui,&name,32.);let response=ui.add(egui::Checkbox::new(&mut checked,label).indeterminate(partial));
                        // Native mixed state: clicking a partial branch selects all.
                        // The actual checkbox state is separate from the expansion state.
                        if response.changed(){
                            if let Some(root)=root{
                                if inherited||partial{rule_change=Some((root.clone(),path.strip_prefix(root).unwrap_or(Path::new("")).to_owned(),checked));}
                                else if exact&&!checked{remove=Some(path.clone());}
                            }else if checked{add=Some(path.clone());}
                        }
                        response.context_menu(|ui|{
                            if ui.button("Copy source path").clicked(){ui.ctx().copy_text(path.display().to_string());ui.close_menu();}
                            if exact&&ui.button("Remove this selected root").clicked(){remove=Some(path.clone());ui.close_menu();}
                        });
                        response.on_hover_text(path.display().to_string());
                    }));

                            }
                        });
                    }
                    PickerSpan::Services=>{
                        let (mut all,partial)=provider_group_selection(providers.keys(),&self.global_selected,&self.global_whole,scope_pending);
                        let selected_count=providers.keys().filter(|id|self.global_selected.contains(*id)).count();
                        ui.horizontal(|ui|{ui.set_min_height(26.);
                            if ui.small_button(if self.global_provider_expanded{"v"}else{">"}).clicked(){self.global_provider_expanded=!self.global_provider_expanded;}
                            if ui.add_enabled(membership_editable&&!providers.is_empty(),egui::Checkbox::new(&mut all,format!("Services ({selected_count}/{})",providers.len())).indeterminate(partial)).on_hover_text("Select all currently listed services, including eligible unloaded descendants. Newly configured services are not automatically added to saved projects. Apply membership changes explicitly.").changed(){
                                self.global_selected.clear();self.global_whole.clear();
                                if all{self.global_selected.extend(providers.keys().cloned());self.global_whole=self.global_selected.clone();}
                                self.global_selection_dirty=!self.provider_membership_changes().is_empty();
                            }
                        });
                    }
                    PickerSpan::Provider(id)=>{
                        let (service,name)=&providers[id];
                        let existing=self.media_connections.iter().any(|c|c.instance.eq_ignore_ascii_case(id));
                        let pending=self.inline_cache.get(id).is_some_and(|cache|cache.rules.as_ref().is_some_and(|r|!r.matches_scope(&cache.saved.scope)));
                        let mixed=pending||(self.global_selected.contains(id)&&!self.global_whole.contains(id));
                        let mut checked=!mixed&&self.global_whole.contains(id);
                        ui.push_id(("picker_provider",id),|ui|ui.horizontal(|ui|{
                            ui.set_min_height(26.);ui.add_space(16.);
                            let expanded=self.inline_expanded.contains(id);
                            if ui.add_enabled(existing&&!self.global_selection_dirty&&self.worker.is_none(),egui::Button::new(if expanded{"v"}else{">"}).small()).clicked(){
                                expand=Some((id.clone(),!expanded));focus=Some(id.clone());
                            }
                            let full=format!("{} | {}",service.label(),name);
                            let label=picker_label(ui,&full,92.);
                            let response=ui.add_enabled(membership_editable,egui::Checkbox::new(&mut checked,label).indeterminate(mixed)).on_hover_text(&full);
                            if response.changed(){
                                if checked{self.global_selected.insert(id.clone());self.global_whole.insert(id.clone());}
                                else{self.global_selected.remove(id);self.global_whole.remove(id);}
                                self.global_selection_dirty=!self.provider_membership_changes().is_empty();
                            }
                            response.context_menu(|ui|{
                                if mixed&&ui.add_enabled(membership_editable,egui::Button::new("Deselect")).clicked(){self.global_selected.remove(id);self.global_whole.remove(id);self.global_selection_dirty=!self.provider_membership_changes().is_empty();ui.close_menu();}
                                if ui.button("Copy service name").clicked(){ui.ctx().copy_text(name.clone());ui.close_menu();}
                            });
                            if ui.add_enabled(existing&&!self.global_selection_dirty&&self.worker.is_none(),egui::Button::new("Details").small().selected(self.picker_focus.as_ref()==Some(id))).clicked(){focus=Some(id.clone());}
                        }));
                    }
                    PickerSpan::Media(id,_)=>{
                        let trusted=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(id)).is_some_and(|c|media_action_allowed(c,MediaAction::Discover,self.media_http_trust.iter().any(|t|t.matches(c)),false));
                        let enabled=cached_tree_editable&&!self.global_selection_dirty;
                        if let Some(cache)=self.inline_cache.get_mut(id){
                            let mut rebuild=false;
                            for index in visible{
                                ui.push_id(("picker_media",id,index),|ui|ui.horizontal(|ui|{
                                    ui.set_min_height(26.);ui.add_space(36.);
                                    let (parent,changed,expand)=ui.add_enabled_ui(enabled,|ui|cache.row_ui(ui,index,trusted&&enabled)).inner;
                                    if changed||expand{focus=Some(id.clone());}
                                    rebuild|=expand;
                                    if let Some(parent)=parent{branch_request=Some((id.clone(),parent));}
                                }));
                            }
                            if rebuild{cache.rebuild();}
                        }else{
                            for _ in visible{ui.horizontal(|ui|{ui.set_min_height(26.);ui.weak("Provider request in progress");});}
                        }
                    }
                }
            }
        });
        if let Some(id)=focus{self.picker_focus=Some(id);}
        if let Some((id,open))=expand{
            if open{
                self.inline_expanded.insert(id.clone());
                if let Some(c)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)).cloned(){self.activate_inline_tree(c);if self.library_inline_id.as_deref()==Some(id.as_str()){self.stash_inline_tree();}}
            }else{self.inline_expanded.remove(&id);}
        }
        if let Some((id,parent))=branch_request{
            if let Some(c)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)).cloned(){
                self.activate_inline_tree(c.clone());
                if self.library_inline_id.as_deref()==Some(id.as_str()){
                    self.picker_focus=Some(id);self.run_inline_browse(ctx,c,Some(parent));
                }
            }
        }
            if let Some((network,include))=group_change{
                if let Err(e)=self.set_source_group(network,include){self.status=e.to_string();self.status_error=true;}
            }
            if let Some(path)=remove{
                self.sources.retain(|p|p!=&path);self.refreshable_sources.retain(|p|p!=&path);self.subtree_refresh.retain(|r|r.source!=path);self.source_selection.retain(|r|r.source!=path);self.source_changed();
            }
            if let Some((root,relative,include))=rule_change{
                let mut next=self.source_selection.clone();
                disc_archive::refresh::set_source_selection(&mut next,&root,&relative,include);
                match disc_archive::refresh::validate_selection(&self.sources,&next){
                    Ok(())=>{self.source_selection=next;self.source_changed();}
                    Err(e)=>{self.status=e.to_string();self.status_error=true;}
                }
            }
            if let Some(path)=add{self.select_browser_parent(path);}
            if let Some(path)=request{
                if self.local_browser_cache.values().map(Vec::len).sum::<usize>()>=100_000{self.status="Source browse cache limit reached; clear cache first.".into();}
                else{
                    self.spawn_media_review(ctx,"Browsing source directory",move||{
                        let rows=source_directory_children(&path)?;
                        Ok(Work::SourceChildren(path,rows))
                    });
                }
            }

            if self.global_selection_dirty{
                let changes=self.provider_membership_changes();
                if changes.is_empty(){self.reset_provider_membership();}
                else{
                    ui.separator();ui.strong(format!("{} provider selection change(s)",changes.len()));
                    ui.weak("Unchecked providers are removed from the project only if unused; existing partial scopes are preserved unless explicitly changed to entire service. No network requests or archive changes.");
                    for (id,action) in changes{
                        ui.push_id(("membership_change",&id),|ui|ui.horizontal_wrapped(|ui|{
                            ui.label(format!("{id}: {action}"));
                            if ui.add_enabled(membership_editable,egui::Button::new("Revert").small()).clicked(){self.revert_provider_membership(&id);}
                        }));
                    }
                    ui.horizontal_wrapped(|ui|{
                        if ui.add_enabled(membership_editable&&self.global_selection_dirty,primary_button(ui,"Apply provider selection")).clicked(){
                            if let Err(e)=self.apply_provider_membership(){self.status=format!("Cannot change services: {e}");self.status_error=true;}
                        }
                        if ui.button("Discard selection changes").clicked(){self.reset_provider_membership();}
                    });
                }
            }

        // One contextual toolbar, never a second nested tree.
        if self.worker.is_none()&&!self.global_selection_dirty&&self.tab==0{
            if let Some(id)=self.picker_focus.clone(){
                if let Some(c)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)).cloned(){
                    ui.separator();ui.strong(format!("{} | {}",c.service.label(),c.instance));
                    if let Some(entry)=self.global_registry.as_ref().and_then(|r|r.services.iter().find(|e|e.profile.instance.eq_ignore_ascii_case(&id))).cloned(){
                        if disc_archive::media::ServiceProfile::from_connection(&c)!=entry.profile{
                            match disc_archive::media::mapping_update(&c,&entry){
                                Ok(next) if next!=c=>{
                                    ui.weak("New application path mappings available");
                                    if ui.add_enabled(can_adopt,egui::Button::new("Review mapping update")).clicked(){if let Some(revision)=self.project_revision.clone(){self.pending_mapping=Some((revision,c.clone(),entry.clone()));}}
                                }
                                _=>{
                                    ui.weak("Application endpoint or identity differs; saved project connection retained.");
                                    if c.instance==entry.profile.instance&&c.service==entry.profile.service&&c.base_url!=entry.profile.base_url{
                                        if ui.add_enabled(can_adopt,egui::Button::new("Review unused endpoint replacement")).clicked(){if let Some(revision)=self.project_revision.clone(){self.pending_mapping=Some((revision,c.clone(),entry.clone()));}}
                                    }else{ui.weak("Configure a distinct provider ID for a different service or instance identity.");}
                                    if ui.add_enabled(self.worker.is_none()&&!self.initial_source_drafts_pending(),egui::Button::new("Configure separate provider (retain history)")).clicked(){
                                        if let Err(e)=self.start_distinct_provider_draft(&entry){self.status=e.to_string();self.status_error=true;}
                                    }
                                }
                            }
                        }
                    }
                    if ui.button("Edit mappings in settings").clicked(){self.open_provider_mapping_editor(c.clone());}
                    if self.tab==0{
                        let id=c.instance.to_ascii_lowercase();
                        self.activate_inline_tree(c);
                        if self.library_inline_id.as_deref()==Some(id.as_str()){
                            self.inline_provider_ui(ui);
                            if self.worker.is_none(){self.stash_inline_tree();}
                        }
                    }
                }else{self.picker_focus=None;}
            }
        }
        if self.detailed_scope_draft_pending(){
            ui.strong("Detailed media selection pending");
            if ui.button("Return to detailed selection").clicked(){self.tab=13;self.media_config_open=false;self.media_scope_open=true;}
        }
        if self.provider_scope_drafts_pending(){
            let pending=self.pending_cached_scope_ids();
            ui.separator();
            if !pending.is_empty(){ui.strong(format!("{} Library provider scope draft(s) pending",pending.len()));}
            if self.detailed_scope_draft_pending(){ui.weak("Detailed draft must be resolved separately before applying Library scopes.");}
            let mut discard_scope=None;
            for id in &pending{
                let Some(cache)=self.inline_cache.get(id)else{continue;};
                let mut next=cache.saved.clone();next.scope=cache.rules.as_ref().unwrap().scope();
                ui.horizontal_wrapped(|ui|{
                    ui.label(&next.instance);
                    if next.validate().is_err(){ui.colored_label(ui.visuals().warn_fg_color,"Invalid or empty selection");}
                    else if matches!(&cache.saved.scope,Scope::Selected{..}|Scope::Paths{..}|Scope::PathRules{..}){ui.weak("Explicit legacy replacement; review changed scope. Metadata comparison available in provider controls.");}
                    else{ui.weak("Ready to apply");}
                    if ui.add_enabled(self.worker.is_none(),egui::Button::new("Discard this scope draft").small()).clicked(){discard_scope=Some(next.instance.to_ascii_lowercase());}
                });
            }
            if let Some(id)=discard_scope{self.discard_cached_scope_draft(&id);}
            if ui.add_enabled(!pending.is_empty()&&self.worker.is_none()&&!self.global_selection_dirty&&!self.detailed_scope_draft_pending()&&self.burn_requests.is_empty(),primary_button(ui,"Apply all provider scopes")).clicked(){
                if let Err(e)=self.apply_provider_scope_drafts(){self.status=e.to_string();self.status_error=true;}
            }
        }
        self.mapping_repair_ui(ui);
    }
    // Explicit read-only metadata requests; no observation, journal,
    // project or credential writes.
    fn run_inline_browse(&mut self,ctx:&egui::Context,c:disc_archive::media::ConnectionSettings,branch:Option<u64>){
        use disc_archive::media::ServiceProfile;
        if self.worker.is_some()||self.global_selection_dirty||self.library_inline_id.as_deref()!=Some(c.instance.to_ascii_lowercase().as_str())||!self.media_connections.contains(&c){return;}
        let allow_http=self.media_http_trust.iter().any(|t|t.matches(&c));
        if !media_action_allowed(&c,MediaAction::Discover,allow_http,false){return;}
        let project=match (&self.project_path,&self.project_revision){
            (Some(path),Some(revision))=>Some((path.clone(),revision.clone())),
            (None,None)=>None,
            _=>{self.media_result_status="Project revision unavailable; reopen before browsing".into();return;}
        };
        let registered=self.global_registry.as_ref().and_then(|r|r.services.iter().find(|v|v.profile==ServiceProfile::from_connection(&c))).cloned().and_then(|v|Self::registry_base().ok().map(|base|(base,v)));
        self.spawn_media_review(ctx,"Browsing provider metadata",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                check_inline_browse(project.as_ref(),registered.as_ref(),&c,allow_http)?;
                #[cfg(windows)]{
                    use disc_archive::media_api as api;
                    let key=api::load_key(&c)?;let mut get=api::WindowsGet::new(&c,key,allow_http)?;
                    let result=if let Some(id)=branch{
                        let mut draft=c.clone();draft.scope=disc_archive::media::Scope::Selected{roots:vec![],parent_ids:vec![id]};draft.validate()?;
                        let records=api::browse_parent_files(&draft,&mut get)?;
                        MediaActionResult::Browse(build_parent_trees(records)?,Some(id))
                    }else{MediaActionResult::Library(api::discover_library(&c,&mut get)?)};
                    disc_archive::progress::checkpoint()?;
                    check_inline_browse(project.as_ref(),registered.as_ref(),&c,allow_http)?;
                    Ok(result)
                }
                #[cfg(not(windows))]{let _=branch;anyhow::bail!("Media manager connection requires Windows");}
            })().map_err(|e|e.to_string());
            Ok(Work::MediaResult(c,result))
        });
    }
    fn compare_inline_scope(&mut self,ctx:&egui::Context,saved:disc_archive::media::ConnectionSettings,scope:disc_archive::media::Scope){
        if self.dirty||self.worker.is_some()||self.global_selection_dirty||!self.burn_requests.is_empty()||!self.media_connections.contains(&saved){return;}
        let (Some(path),Some(revision))=(self.project_path.clone(),self.project_revision.clone())else{return;};
        let allow_http=self.media_http_trust.iter().any(|t|t.matches(&saved));
        if !media_action_allowed(&saved,MediaAction::Discover,allow_http,false){return;}
        let mut replacement=saved.clone();replacement.scope=scope.clone();
        self.scope_comparison=None;
        self.spawn_media_review(ctx,"Comparing saved and draft scope metadata",move||{
            let result=(||->anyhow::Result<MediaActionResult>{
                let check=||->anyhow::Result<()>{
                    let (p,actual)=disc_archive::project::load_revision(&path)?;
                    if actual!=revision||!p.media_connections.contains(&saved){anyhow::bail!("Saved project or scope changed; reopen before comparing");}
                    if saved.base_url.starts_with("http://")&&!p.media_http_trust.iter().any(|t|t.matches(&saved)){anyhow::bail!("Saved endpoint HTTP authorization required");}
                    Ok(())
                };
                check()?;
                #[cfg(windows)]{
                    use disc_archive::media_api as api;
                    let key=api::load_key(&saved)?;let mut get=api::WindowsGet::new(&saved,key,allow_http)?;
                    let report=api::compare_scope_metadata(&saved,&replacement,&mut get)?;
                    disc_archive::progress::checkpoint()?;check()?;
                    Ok(MediaActionResult::ScopeCompare(path.clone(),revision.clone(),scope,report))
                }
                #[cfg(not(windows))]{let _=replacement;anyhow::bail!("Media manager connection requires Windows");}
            })().map_err(|e|e.to_string());
            Ok(Work::MediaResult(saved,result))
        });
    }
    fn inline_provider_ui(&mut self,ui:&mut egui::Ui){
        use disc_archive::media::HierarchyRules;
        let Some(id)=self.library_inline_id.clone() else{return;};
        let Some(saved)=self.media_connections.iter().find(|c|c.instance.eq_ignore_ascii_case(&id)).cloned() else{self.library_inline_id=None;return;};
        let ready=!self.dirty&&self.worker.is_none()&&self.project_path.is_some()&&self.project_revision.is_some();
        let trusted=self.media_http_trust.iter().any(|t|t.matches(&saved));
        let can_browse=self.worker.is_none()&&!self.global_selection_dirty&&media_action_allowed(&saved,MediaAction::Discover,trusted,false);
        ui.horizontal_wrapped(|ui|{
            if ui.add_enabled(can_browse,egui::Button::new(if self.media_library.is_some(){"Reload library"}else{"Discover library"})).clicked(){self.inline_expanded.insert(id.clone());self.run_inline_browse(ui.ctx(),saved.clone(),None);}
            if ui.add_enabled(self.worker.is_none(),egui::Button::new("Discard draft and collapse")).clicked(){self.discard_cached_scope_draft(&id);}
        });
        if self.library_inline_id.is_none(){return;}
        if !can_browse{ui.weak("Apply provider selection and authorize the exact endpoint before browsing.");}
        else if !ready{ui.weak("Browse metadata without saving the project. Inventory review still requires a saved revision.");}
        if self.media_hierarchy.is_none(){
            ui.label("Saved legacy selection retained. Legacy roots, IDs and path filters can intersect; hierarchical overrides are not equivalent in general.");
            ui.collapsing("Inspect original selection rules",|ui|{
                let text=serde_json::to_string_pretty(&saved.scope).unwrap_or_else(|_|"Scope unavailable".into());
                egui::ScrollArea::vertical().id_salt("legacy_scope_original").max_height(140.).show(ui,|ui|{ui.monospace(&text);});
                if ui.button("Copy original scope").clicked(){ui.ctx().copy_text(text);}
            });
            // Construct potentially large converted rule maps only after
            // an explicit click, not on every render of the provider toolbar.
            if ui.button("Try equivalent hierarchical conversion").on_hover_text("Supported: explicit parent IDs, or parent-bound path filters without advertised-root intersections. Other legacy selections remain unchanged.").clicked(){
                match HierarchyRules::from_legacy_parent_ids(&saved.scope).or_else(||HierarchyRules::from_legacy_parent_paths(&saved)){
                    Some(converted)=>{self.media_hierarchy=Some(converted);self.media_result_status="Equivalent draft prepared; apply explicitly and check sources again.".into();}
                    None=>{self.media_result_status="No exact conversion available. Retain the legacy scope or explicitly create and compare a replacement draft.".into();}
                }
            }
            if ui.button("Start replacement hierarchical draft").on_hover_text("This starts an empty replacement, not a conversion. Existing observations and archive assignments remain unchanged.").clicked(){self.media_hierarchy=Some(HierarchyRules::new(false));}
            if ui.add_enabled(self.worker.is_none()&&self.media_hierarchy.is_none(),egui::Button::new("Inspect legacy selection")).clicked()&&self.inspect_inline_legacy_scope(&id){return;}
        }
        if let Some(rules)=self.media_hierarchy.as_mut(){
            let mixed=!rules.uniform();let mut all=rules.all&&!mixed;
            ui.horizontal_wrapped(|ui|{
                if ui.add(egui::Checkbox::new(&mut all,"Entire service").indeterminate(mixed)).changed(){*rules=HierarchyRules::new(all);}
                if ui.button("Clear selection").clicked(){*rules=HierarchyRules::new(false);}
            });
            ui.weak("Select descendants in the shared tree. Expand a parent to load its files.");
        }
        if let Some(rules)=&self.media_hierarchy{
            let scope=rules.scope();
            let mut next=saved.clone();next.scope=scope;
            let valid=next.validate().is_ok();
            if !valid{ui.weak("Select at least one source, or close and deselect an unused provider in Services.");}
            if valid&&next!=saved{
                ui.weak("Scope changes are pending. Apply all provider scopes below the shared tree.");
                if matches!(&saved.scope,disc_archive::media::Scope::Selected{..}|disc_archive::media::Scope::Paths{..}|disc_archive::media::Scope::PathRules{..}){
                    ui.weak("A legacy replacement can select different parents or files, now or after future library changes. The original scope remains saved until explicit application.");
                    let can_compare=ready&&can_browse&&self.burn_requests.is_empty();
                    if ui.add_enabled(can_compare,egui::Button::new("Compare saved and draft metadata")).on_hover_text("Explicit read-only API checks of both scopes. No file reads, credentials, observations or project changes.").clicked(){
                        self.compare_inline_scope(ui.ctx(),saved.clone(),next.scope.clone());
                    }
                    if let Some((path,revision,original,scope,report))=&self.scope_comparison{
                        if self.project_path.as_ref()==Some(path)&&self.project_revision.as_ref()==Some(revision)&&original==&saved&&scope==&next.scope{
                            ui.label(format!("Metadata comparison: {} saved | {} draft | {} unchanged | {} added | {} removed | {} changed",report.original,report.replacement,report.unchanged,report.added,report.removed,report.changed));
                            ui.weak("Sequential API reads only: not an atomic snapshot, checksum review, or proof of equivalent future selection. Applying remains explicit.");
                            if !report.samples.is_empty(){ui.collapsing(format!("Difference samples ({} of {})",report.samples.len(),report.added+report.removed+report.changed),|ui|{
                                for sample in &report.samples{copyable_label(ui,sample.clone());}
                            });}
                        }else if original.instance==saved.instance{ui.weak("Previous comparison no longer matches this exact saved revision and draft. Compare again if needed.");}
                    }
                }
            }
        }
        if !self.media_result_status.is_empty(){ui.label(&self.media_result_status);}
        let draft_unchanged=self.media_hierarchy.as_ref().map(|r|r.matches_scope(&saved.scope)).unwrap_or(true);
        if ui.add_enabled(ready&&draft_unchanged&&!self.provider_scope_drafts_pending(),egui::Button::new("Open saved inventory / review")).clicked(){
            self.stash_inline_tree();self.tab=13;self.run_media_action(ui.ctx(),saved,MediaAction::Load);
        }
    }
    // Registry mutations may change the meaning of pending project selections.
    // Check again at the persistence boundary, not only in the widgets.
    fn persist_global_registry(&mut self,prior:&disc_archive::media::ServiceRegistry,next:disc_archive::media::ServiceRegistry)->anyhow::Result<()>{
        if !self.registry_reload_allowed(){anyhow::bail!("Finish pending work and apply or discard provider drafts before changing configured services");}
        #[cfg(windows)]{disc_archive::media::ServiceRegistry::save_machine(prior,&next)?;}
        #[cfg(not(windows))]{let _=(prior,&next);anyhow::bail!("Machine media storage requires Windows");}
        self.global_registry=Some(next);
        Ok(())
    }
    fn global_services_ui(&mut self,ui:&mut egui::Ui){
        use disc_archive::media::{ConnectionSettings,Scope,Service,Mapping,RegisteredService,HttpTrust};
        workspace_heading(ui,"APPLICATION SETTINGS","Settings","Application preferences and media services. No project is required.");
        ui.heading("Appearance");
        let previous=current_appearance(ui.ctx());let mut appearance=previous;
        egui::ComboBox::from_id_salt("studio_appearance").selected_text(appearance.name()).show_ui(ui,|ui|{
            for mode in Appearance::ALL{ui.selectable_value(&mut appearance,mode,mode.name());}
        });
        if appearance!=previous{apply_theme(ui.ctx(),appearance);}
        ui.separator();ui.heading("Media service connections");
        ui.weak("Services and path mappings are shared by all Windows users. Administrator access is required to change them.");
        if self.project_path.is_some()&&ui.button("Return to Library / sources").clicked(){self.settings_open=false;self.cancel_legacy_review();self.tab=0;return;}
        if !self.global_registry_attempted&&self.registry_reload_allowed(){self.reload_global_registry();}
        if ui.add_enabled(self.registry_reload_allowed(),egui::Button::new("Reload saved connections")).on_hover_text("Finish pending work and apply or discard provider drafts before reloading configured services.").clicked(){self.reload_global_registry();}
        let Some(registry)=self.global_registry.clone() else{
            ui.label("Machine service registry unavailable. Configure protected storage as administrator.");
            #[cfg(windows)]
            if ui.button("Initialize machine service storage").clicked(){
                match disc_archive::media::machine::provision(){Ok(_)=>self.reload_global_registry(),Err(e)=>{self.status=e.to_string();self.status_error=true;}}
            }
            return;
        };
        let registry_edit_allowed=self.registry_reload_allowed();
        if !registry_edit_allowed{ui.weak("Finish pending work and apply or discard provider drafts in Library / sources before saving or removing configured services. You can continue editing connection details here.");}
        if ui.add_enabled(registry_edit_allowed,egui::Button::new("Review legacy user service profiles")).on_hover_text("Review every profile and mapping before explicit import. Keys and HTTP authorization are never transferred.").clicked(){
            self.legacy_review=None;
            self.legacy_review_scroll_reset=false;
            let result=(||->anyhow::Result<()>{
                #[cfg(windows)]{
                    let legacy=disc_archive::media::ServiceRegistry::load_legacy_user_profiles()?;
                    let review=registry.review_legacy_profiles(&legacy)?;
                    self.stage_legacy_review(review);
                    Ok(())
                }
                #[cfg(not(windows))]{anyhow::bail!("Legacy Windows user profile migration requires Windows")}
            })();
            self.status_error=result.is_err();
            if let Err(e)=result{self.status=e.to_string();}
        }
        if let Some((_,rows))=&self.legacy_review{
            let reset=std::mem::take(&mut self.legacy_review_scroll_reset);
            ui.group(|ui|{
                ui.strong("Review proposed legacy migration");
                ui.label("Only service profiles and mappings are copied. No keys or HTTP authorization are transferred.");
                ui.label(format!("{} review rows",rows.len()));
                legacy_migration_scroll_area(reset).show_rows(ui,24.,rows.len(),|ui,range|{
                    for i in range{
                        ui.add(egui::Label::new(&rows[i]).wrap_mode(egui::TextWrapMode::Extend));
                    }
                });
            });
            let mut commit=false;let mut cancel=false;
            ui.horizontal(|ui|{
                commit=ui.add_enabled(registry_edit_allowed,primary_button(ui,"Import reviewed profiles")).clicked();
                cancel=ui.button("Cancel migration review").clicked();
            });
            if cancel{self.cancel_legacy_review();}
            if commit&&self.registry_reload_allowed(){
                self.legacy_review_scroll_reset=false;
                if let Some((review,_))=self.legacy_review.take(){
                    let result=(||->anyhow::Result<()>{
                        #[cfg(windows)]{self.global_registry=Some(review.commit_machine()?);Ok(())}
                        #[cfg(not(windows))]{let _=review;anyhow::bail!("Legacy Windows user profile migration requires Windows")}
                    })();
                    match result{Ok(())=>{self.status="Reviewed legacy profiles imported; keys and HTTP trust were not migrated.".into();self.status_error=false;},Err(e)=>{self.status=e.to_string();self.status_error=true;}}
                }
            }
            // Do not expose other registry mutation controls while reviewing.
            return;
        }
        for entry in &registry.services{
            ui.horizontal_wrapped(|ui|{
                ui.strong(format!("{} | {}",entry.profile.service.label(),entry.profile.instance));
                if ui.button("Configure").clicked(){
                    match entry.connection(){
                        Ok(c)=>{self.global_edit_id=Some(c.instance.clone());self.global_remove_confirm=false;self.global_http=entry.http_trust.is_some();self.global_draft=Some(c);}
                        Err(e)=>{self.status=e.to_string();self.status_error=true;}
                    }
                }
            });
        }
        if ui.button("Add connection").clicked(){
            self.global_edit_id=None;self.global_remove_confirm=false;self.global_http=false;
            self.global_draft=Some(ConnectionSettings{instance:String::new(),service:Service::Sonarr,base_url:String::new(),mappings:vec![],scope:Scope::All});
        }
        if !self.media_connections.is_empty(){
            ui.collapsing("Adopt an existing project connection",|ui|{
                for c in &self.media_connections{
                    if ui.button(format!("Use {} | {}",c.service.label(),c.instance)).clicked(){
                        let mut draft=c.clone();draft.scope=Scope::All;
                        self.global_draft=Some(draft);self.global_edit_id=None;self.global_remove_confirm=false;self.global_http=false;
                    }
                }
                ui.weak("Copies connection details only. Existing project scope, observation, keys and authorization are not rewritten.");
            });
        }
        if ui.add_enabled(registry_edit_allowed,egui::Button::new("Review machine credential inventory")).on_hover_text("Read-only count of registered, retained and unverified credential files. No key values are read or deleted.").clicked(){
            self.spawn_named(ui.ctx(),"Reviewing machine credentials",move||{
                #[cfg(windows)]{
                    let r=disc_archive::media_api::credential_inventory()?;
                    let mut report=format!("Credential inventory: {} registered, {} retained (may be used by older projects), {} unverified. {} retained endpoints identified. No credentials removed.",r.registered,r.retained,r.unverified,r.identified_retained.len());
                    for c in r.identified_retained{report.push_str(&format!("\n{} | {} | {}",c.service.label(),c.instance,c.base_url));}
                    report.push_str(&format!("\n{} interrupted metadata records (no credential file).",r.interrupted_metadata.len()));
                    for c in r.interrupted_metadata{report.push_str(&format!("\nMetadata only: {} | {} | {}",c.service.label(),c.instance,c.base_url));}
                    Ok(Work::Exported(report))
                }
                #[cfg(not(windows))]{anyhow::bail!("Windows machine credential storage is required")}
            });
        }
        let mut retained_remove=None;
        if !self.media_connections.is_empty(){
            ui.collapsing("Retained credentials from this project",|ui|{
                ui.weak("An old endpoint may still be used by other saved projects. Removing its key revokes future access for every Windows user; no project or archive history is removed. No automatic deletion occurs.");
                for c in &self.media_connections{
                    // The backend rechecks canonical credential identity under
                    // the shared lock, including case and trailing slash aliases.
                    if registry.services.iter().any(|e|e.profile.service==c.service&&e.profile.instance.eq_ignore_ascii_case(&c.instance)&&e.profile.base_url.trim_end_matches('/')==c.base_url.trim_end_matches('/')){continue;}
                    ui.push_id(("retained_key",&c.instance,&c.base_url,c.service.label()),|ui|{
                        ui.label(format!("{} | {} | {}",c.service.label(),c.instance,c.base_url));
                        if ui.add_enabled(registry_edit_allowed,egui::Button::new("Review / remove retained key")).clicked(){
                            retained_remove=Some(c.clone());
                        }
                    });
                }
            });
        }
        let mut save=None;let mut key=None;let mut test=None;let mut remove_global=None;let mut key_status=None;let mut remove_key=None;let mut identify_key=None;let mut cleanup_metadata=None;let mut cancel=false;
        if let Some(c)=self.global_draft.as_mut(){
            let before=(c.instance.clone(),c.service,c.base_url.clone());
            ui.separator();ui.strong("Connection details");
            egui::ComboBox::from_id_salt("global_service_type").selected_text(c.service.label()).show_ui(ui,|ui|{
                for kind in [Service::Sonarr,Service::Radarr,Service::Lidarr]{ui.selectable_value(&mut c.service,kind,kind.label());}
            });
            ui.add_enabled_ui(self.global_edit_id.is_none(),|ui|{editable_field(ui,&mut c.instance,"Unique connection name");});
            editable_field(ui,&mut c.base_url,"Server URL (http/https)");
            if before!=(c.instance.clone(),c.service,c.base_url.clone()){self.global_http=false;}
            ui.strong("Path mappings");
            let mut remove=None;
            for (i,m) in c.mappings.iter_mut().enumerate(){
                ui.push_id(("global_mapping",i),|ui|ui.horizontal_wrapped(|ui|{
                    editable_field(ui,&mut m.remote_root,"Server path");
                    let mut local=m.local_root.to_string_lossy().into_owned();
                    if editable_field(ui,&mut local,"Local or UNC path"){m.local_root=PathBuf::from(local);}
                    if ui.button("Browse").clicked(){if let Some(path)=rfd::FileDialog::new().pick_folder(){m.local_root=path;}}
                    if ui.button("Remove").clicked(){remove=Some(i);}
                }));
            }
            if let Some(i)=remove{c.mappings.remove(i);}
            if ui.button("Add mapping").clicked(){c.mappings.push(Mapping{remote_root:String::new(),local_root:PathBuf::new()});}
            if c.base_url.starts_with("http://"){ui.checkbox(&mut self.global_http,"Trust this exact HTTP endpoint (key travels in clear text)");}
            let entry=RegisteredService{profile:disc_archive::media::ServiceProfile::from_connection(c),http_trust:if self.global_http&&c.base_url.starts_with("http://"){Some(HttpTrust::for_connection(c))}else{None}};
            let valid=entry.connection().is_ok();
            let exact_saved=registry.services.contains(&entry);
            if ui.add_enabled(valid&&registry_edit_allowed,egui::Button::new("Save connection")).clicked(){save=Some(entry.clone());}
            ui.strong("API key");
            if valid{
                ui.collapsing("Recover interrupted metadata cleanup",|ui|{
                    ui.weak("Use the original endpoint listed in the machine inventory. Removes only protected endpoint metadata when no credential exists. Never removes an API key.");
                    if ui.add_enabled(registry_edit_allowed,egui::Button::new("Review metadata cleanup")).clicked(){cleanup_metadata=Some(c.clone());}
                });
            }
            if !exact_saved&&valid{
                ui.weak("For an existing retained key, enter its original service, name and URL. Identification records endpoint metadata only; it does not register or change a key.");
                if ui.add_enabled(registry_edit_allowed,egui::Button::new("Identify existing retained key")).clicked(){identify_key=Some(c.clone());}
                ui.weak("Revoking this exact retained key affects all Windows users and may prevent older projects from refreshing.");
                if ui.add_enabled(registry_edit_allowed,egui::Button::new("Review / remove retained key by identity")).clicked(){retained_remove=Some(c.clone());}
            }
            ui.weak("Stored encrypted on this machine for the exact connection. Save the connection before entering or replacing its key.");
            if ui.add_enabled(exact_saved&&registry_edit_allowed,egui::Button::new("Enter / replace API key")).clicked(){key=Some(entry.clone());}
            if ui.add_enabled(exact_saved,egui::Button::new("Check stored key")).clicked(){key_status=Some(c.clone());}
            ui.collapsing("Remove stored API key",|ui|{
                ui.weak("Removes the machine credential for this exact endpoint. Existing project snapshots and archive history remain; future service requests require a new key.");
                if ui.add_enabled(exact_saved&&registry_edit_allowed,egui::Button::new("Review / remove API key")).clicked(){remove_key=Some(entry.clone());}
            });
            ui.collapsing("Remove global connection",|ui|{
                ui.weak("Removes only this application-wide entry. Existing project snapshots, observations and stored credentials remain.");
                ui.checkbox(&mut self.global_remove_confirm,"Confirm removal from application settings");
                if ui.add_enabled(exact_saved&&self.global_remove_confirm&&registry_edit_allowed,egui::Button::new("Remove connection")).clicked(){remove_global=Some(c.instance.clone());}
            });
            if ui.add_enabled(exact_saved&&(c.base_url.starts_with("https://")||self.global_http),egui::Button::new("Test connection")).clicked(){test=Some((c.clone(),self.global_http));}
            if ui.button("Close editor").clicked(){cancel=true;}
        }
        if let Some(entry)=save{
            let mut next=registry.clone();let replace=self.global_edit_id.as_ref()==Some(&entry.profile.instance);
            match next.upsert(entry.clone(),replace).and_then(|_|self.persist_global_registry(&registry,next)){
                Ok(())=>{self.global_edit_id=Some(entry.profile.instance);self.status="Application service saved; existing project settings unchanged. Review mapping update in Library to adopt it.".into();}
                Err(e)=>{self.status=format!("Service save failed: {e}");self.status_error=true;}
            }
        }
        if let Some(id)=remove_global{
            let mut next=registry.clone();next.services.retain(|e|!e.profile.instance.eq_ignore_ascii_case(&id));
            match self.persist_global_registry(&registry,next){
                Ok(())=>{self.status="Global connection removed; project snapshots and credentials retained.".into();cancel=true;}
                Err(e)=>{self.status=format!("Service removal failed: {e}");self.status_error=true;}
            }
        }
        if cancel{self.global_draft=None;self.global_edit_id=None;self.global_http=false;self.global_remove_confirm=false;}
        if let Some(c)=cleanup_metadata{
            if !self.registry_reload_allowed(){self.status="Finish pending work before metadata cleanup.".into();self.status_error=true;return;}
            self.spawn_named(ui.ctx(),"Recovering interrupted metadata cleanup",move||{
                #[cfg(windows)]{
                    if rfd::MessageDialog::new().set_title("Confirm metadata-only cleanup").set_description(format!("Remove interrupted metadata for {} | {} | {} only if no credential exists?",c.service.label(),c.instance,c.base_url)).set_buttons(rfd::MessageButtons::YesNo).show()!=rfd::MessageDialogResult::Yes{return Ok(Work::Exported("Metadata cleanup cancelled".into()));}
                    disc_archive::media_api::cleanup_interrupted_credential_metadata(&c)?;
                    Ok(Work::Exported("Interrupted endpoint metadata removed; no credentials or project snapshots changed".into()))
                }
                #[cfg(not(windows))]{let _=c;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some(c)=identify_key{
            if !self.registry_reload_allowed(){self.status="Finish pending work before identifying credentials.".into();self.status_error=true;return;}
            self.spawn_named(ui.ctx(),"Identifying retained credential",move||{
                #[cfg(windows)]{disc_archive::media_api::identify_retained_key(&c)?;Ok(Work::Exported("Credential endpoint identified; key and project snapshots unchanged".into()))}
                #[cfg(not(windows))]{let _=c;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some(c)=retained_remove{
            if !self.registry_reload_allowed(){self.status="Finish pending work before removing credentials.".into();self.status_error=true;return;}
            self.spawn_named(ui.ctx(),"Removing retained credential",move||{
                #[cfg(windows)]{let review=disc_archive::media_api::review_credential(&c)?;
                    if !rfd::MessageDialog::new().set_title("Confirm retained credential removal").set_description(format!("Remove the currently reviewed key for {} | {} | {}? This affects every Windows user and may prevent older projects from refreshing.",c.service.label(),c.instance,c.base_url)).set_buttons(rfd::MessageButtons::YesNo).show().eq(&rfd::MessageDialogResult::Yes){return Ok(Work::Exported("Credential removal cancelled".into()));}
                    disc_archive::media_api::delete_retained_key(&c,&review)?;Ok(Work::Exported("Retained API key removed; project snapshots unchanged".into()))}
                #[cfg(not(windows))]{let _=c;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some(entry)=remove_key{
            if !self.registry_reload_allowed(){self.status="Finish pending work before removing credentials.".into();self.status_error=true;return;}
            self.spawn_named(ui.ctx(),"Removing service credential",move||{
                #[cfg(windows)]{
                    let c=entry.connection()?;
                    let review=disc_archive::media_api::review_credential(&c)?;
                    if rfd::MessageDialog::new().set_title("Confirm registered credential removal").set_description(format!("Remove the currently reviewed shared key for {} | {} | {}? This affects every Windows user.",c.service.label(),c.instance,c.base_url)).set_buttons(rfd::MessageButtons::YesNo).show()!=rfd::MessageDialogResult::Yes{return Ok(Work::Exported("Credential removal cancelled".into()));}
                    disc_archive::media_api::delete_key(&entry,&review)?;
                    Ok(Work::Exported("Shared API key removed; project snapshots unchanged".into()))
                }
                #[cfg(not(windows))]{let _=entry;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some(c)=key_status{
            self.spawn_named(ui.ctx(),"Checking stored credential",move||{
                #[cfg(windows)]{let _key=disc_archive::media_api::load_key(&c)?;Ok(Work::Exported("API key is available for this connection".into()))}
                #[cfg(not(windows))]{let _=c;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some(entry)=key{
            if !self.registry_reload_allowed(){self.status="Finish pending work before changing credentials.".into();self.status_error=true;return;}
            self.spawn_named(ui.ctx(),"Saving service credential",move||{
                #[cfg(windows)]{Ok(Work::Exported(if disc_archive::media_api::prompt_and_store_key(&entry)?{"API key stored for this machine and endpoint".into()}else{"Credential entry cancelled".into()}))}
                #[cfg(not(windows))]{let _=entry;anyhow::bail!("Windows machine credential storage is required")}
            });
        }else if let Some((c,trust))=test{
            self.spawn_named(ui.ctx(),"Testing service connection",move||{
                #[cfg(windows)]{let key=disc_archive::media_api::load_key(&c)?;let mut get=disc_archive::media_api::WindowsGet::new(&c,key,trust)?;let v=disc_archive::media_api::detect(&c,&mut get)?;Ok(Work::Exported(format!("Connected: {} {} (API {})",v.application,v.version,v.api)))}
                #[cfg(not(windows))]{let _=(c,trust);anyhow::bail!("Windows media transport is required")}
            });
        }
    }
    fn storage_ui(&mut self,ui:&mut egui::Ui){
        workspace_heading(ui,"SETTINGS / STORAGE","Project storage","Choose where large image staging and temporary helper files are created.");
        studio_card(ui,|ui|{
            ui.heading("Scratch and IMAPI working files");
            ui.label(self.storage.scratch.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||format!("Default: image destination for staging; {} for helpers",std::env::temp_dir().display())));
            ui.horizontal_wrapped(|ui|{
                if ui.button("Choose scratch folder").clicked(){if let Some(p)=rfd::FileDialog::new().pick_folder(){self.storage.scratch=Some(p);self.dirty=true;self.storage_report=None;self.invalidate_burn_preview();}}
                if ui.add_enabled(self.storage.scratch.is_some(),egui::Button::new("Use default")).clicked(){self.storage.scratch=None;self.dirty=true;self.storage_report=None;self.invalidate_burn_preview();}
            });
            ui.label("The app creates private per-operation directories, including IMAPI stash and native helper TEMP/TMP. It does not delete unrelated files. Interrupted operations may leave work folders.");
        });
        studio_card(ui,|ui|{
            ui.heading("Image output");
            ui.label(self.storage.image_output.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"Default: dedicated image folder beside the saved project".into()));
            ui.horizontal_wrapped(|ui|{
                if ui.button("Choose default image folder").clicked(){if let Some(p)=rfd::FileDialog::new().pick_folder(){self.storage.image_output=Some(p);self.dirty=true;self.storage_report=None;}}
                if ui.add_enabled(self.storage.image_output.is_some(),egui::Button::new("Use project folder")).clicked(){self.storage.image_output=None;self.dirty=true;self.storage_report=None;}
            });
            ui.label("Automatic image preparation uses a dedicated folder per saved project under this root. Existing images are never moved or replaced. Manual Create image as remains available. Use local NTFS.");
        });
        if ui.button("Check available storage").clicked(){
            let probe=|p:&std::path::Path|match disc_archive::storage::free_bytes(p){Ok(b)=>format!("{}: {} free",p.display(),gb(b)),Err(e)=>format!("{}: {e:#}",p.display())};
            let helper_default=std::env::temp_dir();
            let mut lines=vec![probe(self.storage.scratch.as_deref().unwrap_or(&helper_default))];
            if let Some(p)=&self.storage.image_output{lines.push(probe(p));}
            else{lines.push("Image destination is checked when selected.".into());}
            self.storage_report=Some(lines.join("\n"));
        }
        if let Some(report)=&self.storage_report{ui.label(report);}
        if let Some(p)=&self.plan{
            if let Some(d)=p.discs.iter().find(|d|d.number==self.image_disc).or_else(||p.discs.first()){
                let payload=d.files.iter().fold(0u64,|sum,f|sum.saturating_add(f.bytes));
                let limit=d.capacity.saturating_sub(p.reserve);
                if let Ok((scratch,output))=disc_archive::storage::requirements(payload,limit,false){
                    ui.label(format!("Disc {} conservative estimate: {} scratch and {} image output; combine when on the same volume.",d.label,gb(scratch),gb(output)));
                }
            }
        }
        if ui.button("Configure media services").clicked(){self.settings_open=true;}
        ui.weak("Settings are saved with a project revision. Project/catalog/journal paths remain explicitly chosen; project saves use a temporary sibling for safe publication. Free-space checks are snapshots, not reservations.");
    }
    fn authorize_exit(&mut self,ctx:&egui::Context)->bool{
        if self.worker.is_some(){return false;}
        self.exit_authorized=true;
        self.close_prompt=false;
        // Do not reset the project or dirty flag: the native window is closing.
        // Subsequent frames must not start work or cancel this authorized close.
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        true
    }
    fn render(&mut self,ctx:&egui::Context){
        if self.exit_authorized{return;}
        let initial_tab=self.tab;
        self.poll();
        if ctx.input(|i|i.viewport().close_requested()){
            if self.project_has_unsaved_work()||self.worker.is_some()||self.wizard.is_some(){
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_prompt=true;
            }else{
                self.exit_authorized=true;
                return;
            }
        }
        if self.close_prompt{
            if let Some(draft)=self.wizard.as_mut(){draft.poll();}
            // This frame is exclusively for the confirmation. Do not dispatch
            // workspace actions, dropped files or automatic media monitoring.
            egui::Window::new("Close application?").collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER,egui::Vec2::ZERO).show(ctx,|ui|{
                    if self.worker.is_some()||self.wizard.as_ref().is_some_and(|d|d.worker.is_some()){ui.label("Work is still running. Wait for it to finish before exiting.");}
                    else{ui.label("Unsaved project changes and unapplied provider selections will be discarded when the application exits.");}
                    if ui.button("Keep working").clicked(){self.close_prompt=false;}
                    if ui.add_enabled(self.worker.is_none()&&!self.wizard.as_ref().is_some_and(|d|d.worker.is_some()),egui::Button::new("Discard and exit")).clicked(){
                        self.authorize_exit(ctx);
                    }
                });
            if self.worker.is_some(){ctx.request_repaint_after(std::time::Duration::from_millis(250));}
            else if !self.close_prompt&&!self.exit_authorized{ctx.request_repaint();}
            return;
        }
        if self.worker.is_none()&&self.wizard.is_none(){
            let dropped=ctx.input(|i|i.raw.dropped_files.clone());
            for f in dropped{if let Some(p)=f.path{self.add(p);if self.plan.is_none(){self.tab=0;}}}
        }
        egui::TopBottomPanel::top("top").frame(chrome_frame(ctx)).show(ctx,|ui|{
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui|{
                ui.vertical(|ui|{
                    ui.label(egui::RichText::new("DISC ARCHIVE STUDIO").size(25.0).strong().color(accent(ui)));
                    ui.label(egui::RichText::new("Archive workspace  /  Windows preview").small().weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                    if ui.add_enabled(self.worker.is_none()&&self.wizard.is_none(),egui::Button::new("Settings")).clicked(){self.settings_open=true;}
                    if self.project_has_unsaved_work(){ui.label(egui::RichText::new("Unsaved changes").strong());}
                });
            });
            ui.add_space(5.0);
            ui.add_enabled_ui(self.worker.is_none()&&self.wizard.is_none(),|ui|{
                ui.horizontal_wrapped(|ui|{
                    ui.menu_button("Project",|ui|{
                    if ui.add_enabled(!self.project_has_unsaved_work()&&self.burn_requests.is_empty(),egui::Button::new("New Project wizard")).clicked(){ui.close_menu();self.begin_project_wizard();}
                    if ui.add_enabled(self.can_open_saved_project(),egui::Button::new("Open project")).clicked(){ui.close_menu();self.open_saved_project_dialog(ctx);}
                    if ui.button("Save project").clicked(){ui.close_menu();self.save_current_project(ctx);}
                if ui.button("Save new project revision (Save As)").clicked(){ui.close_menu();self.save_project_dialog(ctx);}
                    if ui.button("Close project").clicked(){ui.close_menu();self.tab=5;}
                    if ui.add_enabled(self.plan.is_none()&&self.inventory.is_none()&&self.sources.is_empty(),egui::Button::new("Load inventory")).clicked(){ui.close_menu();if let Some(path)=rfd::FileDialog::new().add_filter("Source inventory",&["dai","json"]).pick_file(){
                        self.spawn(ctx,move||Ok(Work::Inventory(serde_json::from_reader(BufReader::new(File::open(path)?))?)));
                    }}
                    if ui.add_enabled(self.inventory.is_some(),egui::Button::new("Save inventory")).clicked(){ui.close_menu();if let Some(path)=rfd::FileDialog::new().add_filter("Source inventory",&["dai"]).set_file_name("inventory.json.dai").save_file(){self.status=Kind::Inventory.normalize(&path).and_then(|path|save_new(path,self.inventory.as_ref().unwrap())).map(|_|"Inventory saved".into()).unwrap_or_else(|e|e.to_string());}}
                    if ui.add_enabled(self.plan.is_none()&&!self.inventory_stale,egui::Button::new("Load plan")).clicked(){ui.close_menu();if let Some(path)=rfd::FileDialog::new().add_filter("Disc plan",&["dap","json"]).pick_file(){let inventory=self.inventory.clone();let marks=self.manual_archive.clone();self.spawn(ctx,move||{let p:Plan=serde_json::from_reader(BufReader::new(File::open(path)?))?;editing::validate(&p)?;for f in p.discs.iter().flat_map(|d|&d.files).chain(&p.oversized){if disc_archive::manual_archive::current_match(&marks,f)?==Some(true){anyhow::bail!("Imported plan contains an externally archived file; create a new plan from the inventory");}}let project=disc_archive::project::Project{inventory,manual_archive:marks,plan:Some(p.clone()),reserve:p.reserve,strategy:p.strategy,..Default::default()};project.validate()?;Ok(Work::Plan(p))});}}
                    if ui.add_enabled(self.plan.is_some(),egui::Button::new("Save plan as")).clicked(){ui.close_menu();if let Some(path)=rfd::FileDialog::new().add_filter("Disc plan",&["dap"]).set_file_name("plan.json.dap").save_file(){let p=self.plan.as_ref().unwrap().clone();self.spawn(ctx,move||{save_new(Kind::Plan.normalize(&path)?,&p)?;Ok(Work::Exported("Plan exported; project changes remain unsaved".into()))});}}
                    if ui.add_enabled(self.plan.is_some(),egui::Button::new("Close plan")).clicked(){ui.close_menu();self.status="Save the plan before closing; use the separate confirmation below.".into();self.tab=3;}
                    });
                    ui.separator();
                    ui.label("Project name");
                    if editable_field(ui,&mut self.project_name,""){self.dirty=true;}
                });
            });
            ui.add_space(6.0);
        });
        egui::TopBottomPanel::bottom("status").frame(chrome_frame(ctx)).show(ctx,|ui|{
            ui.add_space(4.0);
            if self.worker.is_some(){
                let now=std::time::Instant::now();
                let snapshot=self.activity.as_ref().and_then(|a|a.lock().ok().map(|m|*m));
                ui.horizontal_wrapped(|ui|{
                    ui.spinner();
                    ui.strong(snapshot.map(|m|m.event.stage).unwrap_or("Processing request"));
                    if let Some(start)=self.activity_started{ui.label(format!("Elapsed {}",elapsed_text(start.elapsed())));}
                });
                if let Some(meter)=snapshot{render_activity(ui,meter,now);}
                if let Some(flag)=&self.media_cancel{
                    if snapshot.is_some_and(|m|m.event.stage=="Project saved; reloading"){ui.weak("Project saved. Completing reload; cancellation no longer applies.");}
                    else if flag.load(std::sync::atomic::Ordering::Relaxed){
                        ui.weak("Cancellation requested. Waiting for the current operation to finish safely.");
                    }else if ui.button("Cancel review").clicked(){flag.store(true,std::sync::atomic::Ordering::Relaxed);}
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }else{
                ui.horizontal_wrapped(|ui|{
                    ui.strong("Status");
                    if self.status_error{ui.colored_label(ui.visuals().error_fg_color,&self.status);}else{ui.label(&self.status);}
                });
                if let Ok(samples)=self.pass_samples.lock(){
                    if !samples.is_empty(){ui.collapsing("Last operation: measured stage activity",|ui|{
                        egui::ScrollArea::vertical().id_salt("pass_samples").max_height(130.).show(ui,|ui|{
                            for p in samples.iter().filter(|p|p.event.total.is_some()){
                                ui.label(format!("{} | {} / {} {:?} | {}",p.event.stage,p.event.done,p.event.total.unwrap_or(0),p.event.unit,elapsed_text(p.elapsed)));
                            }
                        });
                    });}
                }
            }
            ui.add_space(4.0);
        });
        egui::SidePanel::left("workspace_navigation").exact_width(navigation_width(ctx.screen_rect().width())).resizable(false).frame(chrome_frame(ctx)).show(ctx,|ui|{
            ui.add_space(12.0);
            egui::ScrollArea::vertical().id_salt("workspace_navigation_scroll").show(ui,|ui|{
                ui.add_enabled_ui(self.worker.is_none()&&self.wizard.is_none(),|ui|{
                    for (section,pages) in NAVIGATION{
                        ui.add_space(9.0);
                        ui.label(egui::RichText::new(*section).small().strong().weak());
                        for &(id,label) in *pages{
                            if ui.add_sized([ui.available_width(),36.0],egui::Button::new(egui::RichText::new(label).strong()).selected(self.tab==id)).clicked(){self.tab=id;}
                        }
                    }
                });
            });
        });
        egui::CentralPanel::default().frame(egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(18))).show(ctx,|ui|{
            if self.burn_progress.is_some(){ui.heading("Active burning jobs");for (id,stage) in &self.burn_stages{
                ui.label(id);
                match stage{
                    disc_archive::optical::BurnStage::WritingProgress{written_sectors,total_sectors}=>{
                        if let Some(fraction)=disc_archive::progress::display_fraction(*written_sectors,*total_sectors){
                            ui.add(egui::ProgressBar::new(fraction).text(format!("Data written: {:.1}% (finalization and verification separate)",fraction*100.0)));
                        }else{ui.weak("Data-writing progress unavailable");}
                        if let Some(meter)=self.burn_meters.get(id){
                            if let Some(eta)=meter.remaining(std::time::Instant::now()){ui.label(format!("Estimated data-writing time remaining: {}",elapsed_text(eta)));}
                        }
                    }
                    disc_archive::optical::BurnStage::Activity(event)=>{
                        ui.label(event.stage);
                        if let Some(meter)=self.burn_meters.get(id){render_activity(ui,*meter,std::time::Instant::now());}
                    }
                    _=>{ui.label(format!("{stage:?}"));}
                }
            }}
            ui.add_enabled_ui(self.worker.is_none()&&self.wizard.is_none(),|ui|{
                let rendered_tab=self.tab;
                let last_tab=ctx.data(|d|d.get_temp::<usize>(egui::Id::new("last_rendered_workspace")));
                let mut scroll=egui::ScrollArea::vertical().id_salt(("workspace",rendered_tab)).auto_shrink([false,false]);
                if workspace_scroll_reset(last_tab,rendered_tab){scroll=scroll.vertical_scroll_offset(0.);}
                ctx.data_mut(|d|d.insert_temp(egui::Id::new("last_rendered_workspace"),rendered_tab));
                scroll.show(ui,|ui|match rendered_tab{
                11=>self.overview_ui(ui,ctx),
                0=>self.sources_ui(ui,ctx),
                1=>self.planner_ui(ui,ctx),
                2=>self.comparison_ui(ui),
                4=>self.duplicates_ui(ui),
                6=>self.catalog_ui(ui,ctx),
                7=>self.image_ui(ui,ctx),
                8=>self.drives_ui(ui,ctx),
                9=>self.jobs_ui(ui,ctx),
                10=>self.burn_ui(ui,ctx),
                12=>self.storage_ui(ui),
                13=>self.media_settings_ui(ui),
                14=>{self.settings_open=true;self.tab=11;},
                5=>{ui.heading("Close project");ui.label("Closing the project discards unsaved project settings, inventory, plan and unapplied provider selections. Saved files, catalogs and journals are not deleted.");
                if self.initial_source_drafts_pending(){ui.strong("Provider selection drafts remain unapplied.");if ui.button("Review provider drafts").clicked(){self.tab=0;}}
                else if self.dirty{ui.strong("Unsaved changes remain.");if ui.button("Save project").clicked(){self.save_current_project(ctx);}
                if ui.button("Save new project revision (Save As)").clicked(){self.save_project_dialog(ctx);}}
                let close_label=if self.project_has_unsaved_work(){"Discard unsaved work and close project"}else{"Confirm close project"};
                if ui.add_enabled(self.worker.is_none(),egui::Button::new(close_label)).clicked(){*self=Self::default();}if ui.button("Cancel").clicked(){self.tab=11;}},
                _=>{ui.label("Closing disc plan discards unsaved edits.");if ui.button("Confirm close plan").clicked(){self.plan=None;self.selected=None;self.dirty=true;self.tab=0;self.status="Plan closed".into();}if ui.button("Cancel").clicked(){self.tab=1;}}
            });});
        });
        if self.wizard.is_some(){self.project_wizard_ui(ctx);return;}
        if self.settings_open{
            let mut open=true;
            egui::Window::new("Application settings").id(egui::Id::new("application_settings_dialog")).open(&mut open).resizable(true).default_width(740.).vscroll(true).show(ctx,|ui|{ui.add_enabled_ui(self.worker.is_none(),|ui|self.global_services_ui(ui));});
            if !open{self.settings_open=false;self.cancel_legacy_review();}
        }
        if self.tab!=initial_tab{if self.tab!=0&&self.worker.is_none(){self.stash_inline_tree();}self.burn_confirm=false;self.verify_confirm=false;self.reconcile_confirm=false;self.manual_confirm=false;if self.tab==1{self.media_checked=None;}}
        self.maybe_autosave(ctx);
        self.monitor_media(ctx);
    }
}
impl eframe::App for Studio{
    fn update(&mut self,ctx:&egui::Context,_frame:&mut eframe::Frame){self.render(ctx);}
}
fn elapsed_text(value:std::time::Duration)->String{
    let secs=value.as_secs();
    if secs>=3600{format!("{}h {:02}m {:02}s",secs/3600,(secs/60)%60,secs%60)}
    else{format!("{:02}m {:02}s",secs/60,secs%60)}
}
fn render_activity(ui:&mut egui::Ui,m:disc_archive::progress::Snapshot,now:std::time::Instant){
    use disc_archive::progress::Unit;
    let quantity=|n:u64|match m.event.unit{
        Unit::Bytes=>if n>=1_000_000_000{gb(n)}else{format!("{:.1} MB",n as f64/1e6)},
        Unit::Files=>format!("{n} files"),
    };
    if let Some(fraction)=m.fraction(){
        let text=format!("{} / {}  ({:.1}%)",quantity(m.event.done),quantity(m.event.total.unwrap_or(0)),fraction*100.0);
        ui.add(egui::ProgressBar::new(fraction).text(text));
    }else if m.event.done>0{ui.label(format!("Processed {} (total unknown)",quantity(m.event.done)));}
    else{ui.weak("Waiting for measurable progress");}
    ui.horizontal_wrapped(|ui|{
        if let Some(rate)=m.byte_rate(now){ui.label(format!("{:.1} MB/s",rate/1e6));}
        if let Some(eta)=m.remaining(now){ui.strong(format!("Stage ETA: {}",elapsed_text(eta)));}
        else{ui.weak("Stage ETA unavailable");}
    });
    ui.weak("Estimates apply to the current stage only; final verification and completion are separate.");
}
#[cfg(test)]
#[test]
fn recording_measurements_keep_interrupted_passes_separate(){
    use disc_archive::optical::BurnStage;
    use disc_archive::progress::{Event,Unit};
    use std::time::{Duration,Instant};
    let mut studio=Studio::default();
    let (tx,rx)=mpsc::channel();
    studio.burn_progress=Some(rx);
    let start=Instant::now()-Duration::from_secs(20);
    let activity=|done|BurnStage::Activity(Event{stage:"Checksum",done,total:Some(100),unit:Unit::Bytes});
    for (id,at,stage) in [
        ("A",0,activity(0)),("B",0,activity(0)),
        ("A",3,activity(25)),("A",4,BurnStage::CheckingMedia),
        ("A",9,activity(25)),("B",10,activity(50)),
        ("A",12,activity(50)),
        ("A",13,BurnStage::WritingProgress{written_sectors:101,total_sectors:100}),
        ("A",15,activity(50)),("A",18,activity(75))]{
        tx.send((id.into(),stage,start+Duration::from_secs(at))).unwrap();
    }
    studio.poll_burn_progress();
    let a=&studio.burn_passes["A"];
    assert_eq!(a.len(),3);
    assert_eq!(a.iter().map(|p|p.elapsed.as_secs()).collect::<Vec<_>>(),vec![3,3,3]);
    assert_eq!(a.iter().map(|p|p.event.done).collect::<Vec<_>>(),vec![25,50,75]);
    assert_eq!(studio.burn_passes["B"].len(),1);
    assert_eq!(studio.burn_passes["B"][0].elapsed,Duration::from_secs(10));
    assert_eq!(studio.burn_meters["A"].remaining(start+Duration::from_secs(20)),Some(Duration::from_secs(3)));
    // A result must retain queued final measurements before dropping progress.
    let (finish,worker)=mpsc::channel();
    studio.worker=Some(worker);
    tx.send(("A".into(),activity(100),start+Duration::from_secs(20))).unwrap();
    finish.send(Work::Error("Synthetic worker completion".into())).unwrap();
    studio.poll();
    assert_eq!(studio.burn_passes["A"][2].event.done,100);
    assert!(studio.burn_progress.is_none());
    assert!(studio.burn_meters.is_empty());
}
#[cfg(test)]
#[test]
fn queued_recording_progress_uses_producer_timestamps(){
    use disc_archive::optical::BurnStage;
    use std::time::{Duration,Instant};
    let mut studio=Studio::default();
    let (tx,rx)=mpsc::channel();
    studio.burn_progress=Some(rx);
    let start=Instant::now()-Duration::from_secs(8);
    for (id,at,done,total) in [("A",0,0,100),("B",1,0,200),("A",5,25,100),("B",5,100,200)]{
        tx.send((id.into(),BurnStage::WritingProgress{written_sectors:done,total_sectors:total},start+Duration::from_secs(at))).unwrap();
    }
    studio.poll();
    let now=start+Duration::from_secs(8);
    assert_eq!(studio.burn_meters["A"].remaining(now),Some(Duration::from_secs(15)));
    assert_eq!(studio.burn_meters["B"].remaining(now),Some(Duration::from_secs(4)));
    assert_eq!(studio.burn_passes["A"][0].elapsed,Duration::from_secs(5));
    assert_eq!(studio.burn_passes["B"][0].elapsed,Duration::from_secs(4));
    assert!(studio.burn_meters["A"].remaining(start+Duration::from_secs(16)).is_none());
    tx.send(("A".into(),BurnStage::WritingProgress{written_sectors:101,total_sectors:100},now)).unwrap();
    studio.poll();
    assert!(!studio.burn_meters.contains_key("A"));
    assert!(studio.burn_meters.contains_key("B"));
    assert!(studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn committed_reload_survives_late_cancellation_and_reports_revision_mismatch(){
    let dir=tempfile::tempdir().unwrap();let path=dir.path().join("saved.json.das");
    disc_archive::project::create_managed(&path,&disc_archive::project::Project::default()).unwrap();
    let (_,revision)=disc_archive::project::load_revision(&path).unwrap();let before=std::fs::read(&path).unwrap();
    let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    disc_archive::progress::cancellable(flag,||{
        assert!(matches!(reload_committed_project(path.clone(),revision.clone()).unwrap(),Work::Project(..)));
        assert!(disc_archive::progress::checkpoint().is_err());
    });
    let result=reload_committed_project(path.clone(),"wrong-revision".into());
    assert!(matches!(result,Err(e) if e.to_string().contains("Project was saved")));
    assert_eq!(std::fs::read(&path).unwrap(),before);
}
fn provider_group_selection<'a>(ids:impl Iterator<Item=&'a String>,selected:&std::collections::BTreeSet<String>,whole:&std::collections::BTreeSet<String>,pending:bool)->(bool,bool){
    let mut count=0usize;let mut any=false;let mut all=true;
    for id in ids{let key=id.to_ascii_lowercase();count+=1;any|=selected.contains(&key);all&=selected.contains(&key)&&whole.contains(&key);}
    let all=!pending&&count>0&&all;
    (all,pending||(!all&&any))
}
#[cfg(test)]
#[test]
fn provider_group_state_is_explicit_and_ignores_unlisted_providers(){
    use std::collections::BTreeSet;
    let ids=vec!["tv".to_owned(),"music".to_owned()];
    let mut selected=BTreeSet::new();let mut whole=BTreeSet::new();
    assert_eq!(provider_group_selection(ids.iter(),&selected,&whole,false),(false,false));
    selected.insert("tv".into());
    assert_eq!(provider_group_selection(ids.iter(),&selected,&whole,false),(false,true));
    whole.insert("tv".into());selected.insert("music".into());whole.insert("music".into());
    assert_eq!(provider_group_selection(ids.iter(),&selected,&whole,false),(true,false));
    let mixed_case=vec!["TV".to_owned(),"Music".to_owned()];
    assert_eq!(provider_group_selection(mixed_case.iter(),&selected,&whole,false),(true,false));
    assert_eq!(provider_group_selection(mixed_case.iter(),&selected,&whole,true),(false,true));
    assert_eq!(provider_group_selection(ids.iter(),&selected,&whole,true),(false,true));
    let mut expanded=ids.clone();expanded.push("new".into());
    assert_eq!(provider_group_selection(expanded.iter(),&selected,&whole,false),(false,true));
    assert!(!selected.contains("new"));assert!(!whole.contains("new"));
    assert_eq!(provider_group_selection(std::iter::empty(),&selected,&whole,false),(false,false));
}
// Record the step actually rendered, not the requested next step.
// Ordinary frames retain the scroll position; every entry (including Back)
// and a fresh wizard starts at the top.
fn wizard_scroll_reset(rendered:&mut Option<usize>,step:usize)->bool{
    let reset=*rendered!=Some(step);
    *rendered=Some(step);
    reset
}
#[cfg(test)]
#[test]
fn wizard_actual_render_preserves_draft_and_resets_on_forward_and_back(){
    use disc_archive::media::{ConnectionSettings,Scope,Service,ServiceRegistry};
    for width in [800.,1200.]{
        let ctx=egui::Context::default();
        let mut studio=Studio::default();
        studio.global_registry=Some(ServiceRegistry::default());
        studio.global_registry_attempted=true;
        studio.project_name="Existing workspace".into();
        assert!(studio.begin_project_wizard());
        let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let draft=studio.wizard.as_mut().unwrap();
        draft.project_name="Wizard fixture".into();
        draft.media_connections=vec![c.clone()];
        draft.reset_provider_membership();
        for step in [0,0,1,2,3,4,3,2,1,0]{
            studio.wizard_step=step;
            let input=egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(width,600.))),..Default::default()};
            let out=ctx.run(input,|ctx|studio.project_wizard_ui(ctx));
            assert!(!out.shapes.is_empty(),"wizard step {step} produced no UI");
            assert_eq!(studio.wizard_rendered_step,Some(step));
            assert_eq!(studio.wizard_step,step);
            let draft=studio.wizard.as_ref().unwrap();
            assert_eq!(draft.project_name,"Wizard fixture");
            assert_eq!(draft.media_connections,vec![c.clone()]);
            assert!(draft.global_selected.contains("fixture"));
            assert!(draft.worker.is_none()&&!draft.dirty);
            assert_eq!(studio.project_name,"Existing workspace");
            assert!(studio.media_connections.is_empty()&&studio.worker.is_none());
        }
    }
}
#[cfg(test)]
#[test]
fn wizard_escape_input_cancels_idle_draft_without_touching_parent(){
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    studio.wizard.as_mut().unwrap().project_name="Discarded draft".into();
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let _=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_some());
    let _=ctx.run(frame(vec![egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed:true,repeat:false,modifiers:egui::Modifiers::NONE}]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(studio.worker.is_none()&&!studio.dirty&&!studio.wizard_cancel_pending);
}
#[cfg(test)]
#[test]
fn wizard_escape_does_not_cancel_while_worker_active(){
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    let (tx,rx)=std::sync::mpsc::channel();
    studio.wizard.as_mut().unwrap().worker=Some(rx);
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let escape=|pressed|egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed,repeat:false,modifiers:egui::Modifiers::NONE};
    let _=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.as_ref().unwrap().worker.is_some());
    assert!(!studio.wizard_cancel_pending);
    tx.send(Work::Error("fixture worker completed".into())).unwrap();
    let _=ctx.run(frame(vec![escape(false)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.as_ref().unwrap().worker.is_none());
    assert!(!studio.wizard_cancel_pending);
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(studio.worker.is_none()&&!studio.dirty&&!studio.wizard_cancel_pending);
}
#[cfg(test)]
#[test]
fn wizard_escape_input_preserves_open_settings_and_pending_review(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    let registry=ServiceRegistry::default();
    studio.global_registry=Some(registry.clone());
    studio.global_registry_attempted=true;
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    let mut legacy=registry.clone();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let review=registry.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    studio.wizard.as_mut().unwrap().legacy_review=Some((review,rows));
    studio.settings_open=true;
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let escape=|pressed|egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed,repeat:false,modifiers:egui::Modifiers::NONE};
    let _=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.settings_open&&!studio.wizard_cancel_pending);
    let mut draft=studio.wizard.take().unwrap();
    assert!(draft.legacy_review.is_some());
    assert_eq!(draft.global_registry.as_ref(),Some(&registry));
    studio.close_wizard_settings(&mut draft);
    assert!(draft.legacy_review.is_none());
    studio.wizard=Some(draft);
    let _=ctx.run(frame(vec![escape(false)]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.global_registry.as_ref(),Some(&registry));
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_escape_input_does_not_steal_open_popup(){
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=2;
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let escape=|pressed|egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed,repeat:false,modifiers:egui::Modifiers::NONE};
    let popup=egui::Id::new("wizard_popup_guard_fixture");
    let _=ctx.run(frame(vec![]),|ctx|{
        studio.project_wizard_ui(ctx);
        ctx.memory_mut(|m|m.open_popup(popup));
    });
    let _=ctx.run(frame(vec![escape(true)]),|ctx|{
        assert!(ctx.memory(|m|m.any_popup_open()));
        studio.project_wizard_ui(ctx);
        assert!(ctx.input(|i|i.key_pressed(egui::Key::Escape)));
        ctx.memory_mut(|m|m.close_popup());
    });
    assert!(studio.wizard.is_some()&&!studio.wizard_cancel_pending);
    let _=ctx.run(frame(vec![escape(false)]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_escape_preserves_focused_input(){
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let escape=|pressed|egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed,repeat:false,modifiers:egui::Modifiers::NONE};
    let field=egui::Id::new("wizard_focus_guard_fixture");
    let mut value=String::from("fixture");
    let _=ctx.run(frame(vec![]),|ctx|{
        egui::Area::new(field.with("area")).show(ctx,|ui|{
            ui.add(egui::TextEdit::singleline(&mut value).id(field)).request_focus();
        });
        studio.project_wizard_ui(ctx);
        assert_eq!(studio.wizard_previous_focus,Some(field));
    });
    let _=ctx.run(frame(vec![escape(true)]),|ctx|{
        assert!(ctx.memory(|m|m.had_focus_last_frame(field)));
        assert!(!ctx.wants_keyboard_input(),"egui releases focus before wizard rendering");
        studio.project_wizard_ui(ctx);
        assert!(ctx.input(|i|i.key_pressed(egui::Key::Escape)));
        ctx.memory_mut(|m|m.surrender_focus(field));
    });
    assert!(studio.wizard.is_some()&&!studio.wizard_cancel_pending);
    let _=ctx.run(frame(vec![escape(false)]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_held_escape_after_focus_release_requires_new_press(){
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    let escape=|pressed,repeat|egui::Event::Key{key:egui::Key::Escape,physical_key:Some(egui::Key::Escape),pressed,repeat,modifiers:egui::Modifiers::NONE};
    let field=egui::Id::new("wizard_held_escape_fixture");
    let mut value=String::from("fixture");
    let _=ctx.run(frame(vec![]),|ctx|{
        egui::Area::new(field.with("area")).show(ctx,|ui|{
            ui.add(egui::TextEdit::singleline(&mut value).id(field)).request_focus();
        });
        studio.project_wizard_ui(ctx);
        assert_eq!(studio.wizard_previous_focus,Some(field));
    });
    let _=ctx.run(frame(vec![escape(true,false)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_some()&&!studio.wizard_cancel_pending);
    for _ in 0..3{
        let _=ctx.run(frame(vec![escape(true,true)]),|ctx|studio.project_wizard_ui(ctx));
        assert!(studio.wizard.is_some()&&!studio.wizard_cancel_pending);
    }
    let _=ctx.run(frame(vec![escape(false,false)]),|ctx|studio.project_wizard_ui(ctx));
    let _=ctx.run(frame(vec![escape(true,false)]),|ctx|studio.project_wizard_ui(ctx));
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_pointer_navigation_uses_rendered_footer_buttons(){
    fn locate(shape:&egui::Shape,label:&str)->Option<egui::Pos2>{
        match shape{
            egui::Shape::Text(t) if t.galley.text()==label=>Some(t.pos+t.galley.rect.center().to_vec2()),
            egui::Shape::Vec(shapes)=>shapes.iter().find_map(|s|locate(s,label)),
            _=>None,
        }
    }
    let ctx=egui::Context::default();
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    studio.project_name="Existing workspace".into();
    assert!(studio.begin_project_wizard());
    studio.wizard_step=1;
    studio.wizard.as_mut().unwrap().extensions="mkv,mp4".into();
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,800.))),events,..Default::default()};
    for (label,expected) in [("Next",2),("Back",1),("Next",2)]{
        let _=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
        let out=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
        let pos=out.shapes.iter().find_map(|s|locate(&s.shape,label)).expect("rendered wizard footer");
        let _=ctx.run(frame(vec![egui::Event::PointerMoved(pos)]),|ctx|studio.project_wizard_ui(ctx));
        for pressed in [true,false]{
            let _=ctx.run(frame(vec![egui::Event::PointerButton{pos,button:egui::PointerButton::Primary,pressed,modifiers:egui::Modifiers::NONE}]),|ctx|studio.project_wizard_ui(ctx));
        }
        assert_eq!(studio.wizard_step,expected,"pointer click on {label}");
        assert_eq!(studio.wizard.as_ref().unwrap().extensions,"mkv,mp4");
        assert_eq!(studio.project_name,"Existing workspace");
    }
    // A real pointer cancellation must discard the edited draft, not the parent.
    let _=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
    let out=ctx.run(frame(vec![]),|ctx|studio.project_wizard_ui(ctx));
    let pos=out.shapes.iter().find_map(|s|locate(&s.shape,"Cancel")).expect("rendered Cancel footer");
    let _=ctx.run(frame(vec![egui::Event::PointerMoved(pos)]),|ctx|studio.project_wizard_ui(ctx));
    for pressed in [true,false]{
        let _=ctx.run(frame(vec![egui::Event::PointerButton{pos,button:egui::PointerButton::Primary,pressed,modifiers:egui::Modifiers::NONE}]),|ctx|studio.project_wizard_ui(ctx));
    }
    assert!(studio.wizard.is_none());
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(!studio.dirty&&studio.worker.is_none());
    // Reopening after a rendered Cancel must start a fresh draft, not resurrect edits.
    assert!(studio.begin_project_wizard());
    assert_eq!(studio.wizard_step,0);
    assert_eq!(studio.wizard_rendered_step,None);
    assert_eq!(studio.wizard.as_ref().unwrap().extensions,studio.extensions);
    assert_eq!(studio.project_name,"Existing workspace");
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_scroll_resets_on_each_entry_but_not_idle_frames(){
    let mut rendered=None;
    assert!(wizard_scroll_reset(&mut rendered,0));
    assert!(!wizard_scroll_reset(&mut rendered,0));
    assert!(wizard_scroll_reset(&mut rendered,1));
    assert!(!wizard_scroll_reset(&mut rendered,1));
    assert!(wizard_scroll_reset(&mut rendered,0));
    assert!(!wizard_scroll_reset(&mut rendered,0));
    let mut studio=Studio::default();
    studio.wizard_rendered_step=Some(4);
    assert!(studio.begin_project_wizard());
    assert_eq!(studio.wizard_step,0);
    assert_eq!(studio.wizard_rendered_step,None);
    assert!(wizard_scroll_reset(&mut studio.wizard_rendered_step,0));
}
fn legacy_review_rows(review:&disc_archive::media::LegacyMigrationReview)->Vec<String>{
    review.review_lines().into_iter().flat_map(|entry|entry.lines().map(str::to_owned).collect::<Vec<_>>()).collect()
}
fn legacy_migration_scroll_area(reset:bool)->egui::ScrollArea{
    let area=egui::ScrollArea::both().id_salt("legacy_migration_review").max_height(280.).auto_shrink([false,true]);
    if reset{area.scroll_offset(egui::Vec2::ZERO)}else{area}
}
#[cfg(test)]
#[test]
fn legacy_migration_rendered_scroll_retains_offset_until_reset(){
    let ctx=egui::Context::default();
    let render=|seed:bool,reset:bool|{
        let mut offset=egui::Vec2::ZERO;
        let _=ctx.run(egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(640.,480.))),..Default::default()},|ctx|{
            egui::CentralPanel::default().show(ctx,|ui|{
                let mut area=legacy_migration_scroll_area(reset);
                if seed{area=area.scroll_offset(egui::vec2(100.,200.));}
                offset=area.show_rows(ui,24.,100,|ui,range|{
                    for _ in range{ui.allocate_space(egui::vec2(1600.,24.));}
                }).state.offset;
            });
        });
        offset
    };
    render(false,false);
    let scrolled=render(true,false);
    assert!(scrolled.x>0.&&scrolled.y>0.);
    assert_eq!(render(false,false),scrolled);
    assert_eq!(render(false,true),egui::Vec2::ZERO);
    let scrolled_again=render(true,false);
    assert!(scrolled_again.x>0.&&scrolled_again.y>0.);
    assert_eq!(render(false,false),scrolled_again);
}
#[cfg(test)]
#[test]
fn legacy_migration_rendered_scroll_responds_to_mouse_wheel(){
    let ctx=egui::Context::default();
    let render=|events:Vec<egui::Event>|{
        let mut result=(egui::Vec2::ZERO,egui::Rect::NOTHING);
        let _=ctx.run(egui::RawInput{
            screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(640.,480.))),
            events,..Default::default()
        },|ctx|{
            egui::CentralPanel::default().show(ctx,|ui|{
                let out=legacy_migration_scroll_area(false).show_rows(ui,24.,100,|ui,range|{
                    for _ in range{ui.allocate_space(egui::vec2(1600.,24.));}
                });
                result=(out.state.offset,out.inner_rect);
            });
        });
        result
    };
    let _=render(vec![]);
    let (initial,rect)=render(vec![]);
    assert_eq!(initial,egui::Vec2::ZERO);
    let _=render(vec![egui::Event::PointerMoved(rect.center())]);
    let (scrolled,_)=render(vec![egui::Event::MouseWheel{
        unit:egui::MouseWheelUnit::Point,delta:egui::vec2(-120.,-180.),modifiers:egui::Modifiers::NONE
    }]);
    assert!(scrolled.x>0.&&scrolled.y>0.,"wheel must move both axes: {scrolled:?}");
    let (retained,_)=render(vec![]);
    assert!(retained.x>=scrolled.x&&retained.y>=scrolled.y);
    // Use a fresh context for the reset test above; this test deliberately
    // does not demand immediate reset while wheel smoothing is in flight.
}
#[cfg(test)]
#[test]
fn legacy_review_staging_resets_only_nonempty_proposals(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let prior=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let mut legacy=prior.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut studio=Studio::default();
    studio.global_registry=Some(prior.clone());studio.global_registry_attempted=true;
    studio.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    assert!(studio.legacy_review.is_some());
    assert!(std::mem::take(&mut studio.legacy_review_scroll_reset));
    assert!(!std::mem::take(&mut studio.legacy_review_scroll_reset));
    studio.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    studio.stage_legacy_review(prior.review_legacy_profiles(&prior).unwrap());
    assert!(studio.legacy_review.is_none());
    assert!(!std::mem::take(&mut studio.legacy_review_scroll_reset));
    assert_eq!(studio.global_registry.as_ref(),Some(&prior));
    assert!(!studio.dirty&&studio.worker.is_none());
    studio.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    assert!(studio.legacy_review.is_some()&&std::mem::take(&mut studio.legacy_review_scroll_reset));
}
#[cfg(test)]
#[test]
fn legacy_migration_scroll_reset_is_one_shot(){
    let mut studio=Studio::default();
    assert!(!std::mem::take(&mut studio.legacy_review_scroll_reset));
    for _ in 0..2{
        studio.legacy_review_scroll_reset=true;
        assert!(std::mem::take(&mut studio.legacy_review_scroll_reset));
        assert!(!std::mem::take(&mut studio.legacy_review_scroll_reset));
    }
}
#[cfg(test)]
#[test]
fn legacy_review_scroll_reset_isolated_between_contexts_and_dismissal(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let prior=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let mut legacy=prior.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut parent=Studio::default();
    let mut draft=Studio::default();
    parent.global_registry=Some(prior.clone());draft.global_registry=Some(prior.clone());
    parent.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    draft.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    parent.cancel_legacy_review();
    assert!(!parent.legacy_review_scroll_reset&&parent.legacy_review.is_none());
    assert!(draft.legacy_review_scroll_reset&&draft.legacy_review.is_some());
    assert!(std::mem::take(&mut draft.legacy_review_scroll_reset));
    assert!(!std::mem::take(&mut draft.legacy_review_scroll_reset));
    parent.stage_legacy_review(prior.review_legacy_profiles(&legacy).unwrap());
    draft.cancel_legacy_review();
    assert!(parent.legacy_review_scroll_reset&&parent.legacy_review.is_some());
    assert!(!draft.legacy_review_scroll_reset&&draft.legacy_review.is_none());
    assert_eq!(parent.global_registry.as_ref(),Some(&prior));
    assert_eq!(draft.global_registry.as_ref(),Some(&prior));
    assert!(!parent.dirty&&!draft.dirty);
}
#[cfg(test)]
#[test]
fn legacy_review_cancellation_preserves_wizard_and_applied_membership(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),scope:Scope::All,mappings:vec![]};
    let prior=ServiceRegistry::default();
    let mut legacy=prior.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut draft=Studio::default();
    draft.global_registry=Some(prior.clone());draft.global_registry_attempted=true;
    draft.media_connections.push(c.clone());draft.reset_provider_membership();
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);draft.legacy_review=Some((review,rows));
    draft.global_selection_dirty=true;
    draft.reload_global_registry();
    assert!(draft.legacy_review.is_some(),"blocked reload must preserve review");
    draft.cancel_legacy_review();
    assert!(draft.legacy_review.is_none());
    // Repeated dismissal must be harmless, including after a new review is staged.
    draft.cancel_legacy_review();
    assert!(draft.legacy_review.is_none());
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    draft.legacy_review=Some((review,rows));
    draft.cancel_legacy_review();
    assert!(draft.legacy_review.is_none());
    assert!(draft.global_selection_dirty);
    assert!(draft.global_selected.contains("fixture"));
    assert_eq!(draft.media_connections,vec![c]);
    assert_eq!(draft.global_registry.as_ref(),Some(&prior));
    assert!(!draft.dirty);
}
#[cfg(test)]
#[test]
fn legacy_review_pointer_cancel_preserves_pending_provider_changes(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    fn locate(shape:&egui::Shape,label:&str)->Option<egui::Pos2>{
        match shape{
            egui::Shape::Text(t) if t.galley.text()==label=>Some(t.pos+t.galley.rect.center().to_vec2()),
            egui::Shape::Vec(shapes)=>shapes.iter().find_map(|s|locate(s,label)),
            _=>None,
        }
    }
    let ctx=egui::Context::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let prior=ServiceRegistry::default();
    let mut legacy=prior.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut studio=Studio::default();
    studio.global_registry=Some(prior.clone());studio.global_registry_attempted=true;
    studio.media_connections.push(c.clone());studio.reset_provider_membership();
    studio.global_selection_dirty=true;
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    studio.legacy_review=Some((review,rows));
    let frame=|events|egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,900.))),events,..Default::default()};
    let mut render=|events|ctx.run(frame(events),|ctx|{
        egui::CentralPanel::default().show(ctx,|ui|studio.global_services_ui(ui));
    });
    let _=render(vec![]);
    let out=render(vec![]);
    let pos=out.shapes.iter().find_map(|s|locate(&s.shape,"Cancel migration review")).expect("rendered review cancellation");
    let _=render(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true,false]{
        let _=render(vec![egui::Event::PointerButton{pos,button:egui::PointerButton::Primary,pressed,modifiers:egui::Modifiers::NONE}]);
    }
    assert!(studio.legacy_review.is_none());
    assert!(studio.global_selection_dirty&&studio.global_selected.contains("fixture"));
    assert_eq!(studio.media_connections,vec![c]);
    assert_eq!(studio.global_registry.as_ref(),Some(&prior));
    assert_eq!(studio.status,"Migration review discarded; nothing saved.");
    assert!(!studio.status_error&&!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_entry_discards_previous_settings_review_without_adoption(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let prior=ServiceRegistry::default();
    let mut legacy=prior.clone();
    legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    let mut studio=Studio::default();
    studio.global_registry=Some(prior.clone());studio.global_registry_attempted=true;
    let rows=legacy_review_rows(&review);
    studio.legacy_review=Some((review,rows));
    studio.settings_open=true;
    assert!(studio.begin_project_wizard());
    assert!(!studio.settings_open&&studio.legacy_review.is_none());
    let draft=studio.wizard.take().unwrap();
    assert!(draft.legacy_review.is_none()&&!draft.settings_open);
    assert_eq!(draft.global_registry.as_ref(),Some(&prior));
    assert!(draft.global_registry_attempted&&draft.media_connections.is_empty());
    studio.sync_wizard_registry(&draft);
    assert_eq!(studio.global_registry.as_ref(),Some(&prior));
    assert!(studio.legacy_review.is_none()&&!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_cancel_survives_settings_context(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut studio=Studio::default();
    studio.global_registry=Some(registry.clone());studio.global_registry_attempted=true;
    assert!(studio.begin_project_wizard());
    let mut draft=studio.wizard.take().unwrap();
    draft.media_connections.push(c.clone());draft.reset_provider_membership();
    let mut legacy=registry.clone();
    let mut extra=c.clone();extra.instance="extra".into();
    legacy.upsert(RegisteredService::from_connection(&extra),false).unwrap();
    let review=registry.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    draft.legacy_review=Some((review,rows));
    studio.settings_open=true;
    assert!(!studio.resolve_wizard_cancel(&mut draft,true));
    assert!(studio.wizard_cancel_pending&&draft.legacy_review.is_some());
    assert!(!studio.resolve_wizard_cancel(&mut draft,false));
    studio.close_wizard_settings(&mut draft);
    assert!(studio.resolve_wizard_cancel(&mut draft,false));
    assert!(!studio.wizard_cancel_pending&&draft.legacy_review.is_none());
    assert_eq!(studio.global_registry.as_ref(),Some(&registry));
    assert_eq!(draft.media_connections,vec![c]);
    assert!(draft.global_selected.contains("fixture")&&!draft.global_selected.contains("extra"));
    assert!(studio.begin_project_wizard());
    assert!(!studio.wizard_cancel_pending);
}
#[cfg(test)]
#[test]
fn wizard_cancel_waits_for_worker_completion(){
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    assert!(studio.begin_project_wizard());
    let mut draft=studio.wizard.take().unwrap();
    let (tx,rx)=std::sync::mpsc::channel();
    draft.worker=Some(rx);
    assert!(!studio.resolve_wizard_cancel(&mut draft,true));
    draft.poll();
    assert!(draft.worker.is_some()&&studio.wizard_cancel_pending);
    assert!(!studio.resolve_wizard_cancel(&mut draft,false));
    tx.send(Work::Error("fixture worker completion".into())).unwrap();
    draft.poll();
    assert!(draft.worker.is_none());
    assert!(studio.resolve_wizard_cancel(&mut draft,false));
    assert!(!studio.wizard_cancel_pending);
    assert_eq!(studio.global_registry,draft.global_registry);
    assert!(studio.begin_project_wizard());
    assert!(!studio.wizard_cancel_pending);
}
#[cfg(test)]
#[test]
fn wizard_cancel_after_successful_browse_keeps_parent_sources_unchanged(){
    let mut studio=Studio::default();
    studio.global_registry=Some(disc_archive::media::ServiceRegistry::default());
    studio.global_registry_attempted=true;
    let parent_root=PathBuf::from("existing-parent-source");
    studio.sources.push(parent_root.clone());
    assert!(studio.begin_project_wizard());
    let mut draft=studio.wizard.take().unwrap();
    let root=PathBuf::from("draft-only-source");
    let (tx,rx)=std::sync::mpsc::channel();
    draft.worker=Some(rx);
    assert!(!studio.resolve_wizard_cancel(&mut draft,true));
    tx.send(Work::SourceChildren(root.clone(),vec![(root.join("child"),true)])).unwrap();
    draft.poll();
    assert!(draft.worker.is_none());
    assert!(draft.local_browser_cache.contains_key(&root));
    assert!(studio.resolve_wizard_cancel(&mut draft,false));
    assert!(!studio.wizard_cancel_pending);
    assert_eq!(studio.sources,vec![parent_root]);
    assert!(!studio.local_browser_cache.contains_key(&root));
    assert_eq!(studio.global_registry,draft.global_registry);
    assert!(!studio.dirty&&studio.worker.is_none());
}
#[cfg(test)]
#[test]
fn wizard_settings_close_discards_review_without_reloading_membership(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Service,Scope};
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let mut studio=Studio::default();
    studio.global_registry=Some(registry.clone());
    studio.global_registry_attempted=true;
    assert!(studio.begin_project_wizard());
    let mut draft=studio.wizard.take().unwrap();
    draft.media_connections.push(c.clone());
    draft.reset_provider_membership();
    let mut legacy=registry.clone();
    let mut extra=c.clone();extra.instance="extra".into();
    legacy.upsert(RegisteredService::from_connection(&extra),false).unwrap();
    let review=registry.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    draft.legacy_review=Some((review,rows));
    studio.settings_open=true;
    studio.close_wizard_settings(&mut draft);
    assert!(!studio.settings_open&&draft.legacy_review.is_none());
    assert!(draft.global_registry_attempted);
    assert_eq!(draft.global_registry.as_ref(),Some(&registry));
    assert_eq!(studio.global_registry.as_ref(),Some(&registry));
    assert_eq!(draft.media_connections,vec![c]);
    assert!(draft.global_selected.contains("fixture"));
    assert!(!draft.global_selected.contains("extra"));
    assert!(!draft.dirty&&draft.worker.is_none());
}
#[cfg(test)]
#[test]
fn legacy_review_virtual_rows_preserve_all_mappings(){
    use disc_archive::media::{ServiceRegistry,RegisteredService,ConnectionSettings,Mapping,Service,Scope};
    let prior=ServiceRegistry::default();
    let mut legacy=prior.clone();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),scope:Scope::All,mappings:(0..100).map(|i|Mapping{remote_root:format!("/tv/{i}"),local_root:PathBuf::from(format!(r"C:\fixture\{i}"))}).collect()};
    legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    let rows=legacy_review_rows(&review);
    assert_eq!(rows.len(),101);
    assert!(rows[0].contains("fixture"));
    assert!(rows.iter().any(|r|r.contains("/tv/99")));
    assert!(rows.iter().all(|r|!r.contains('\n')));
    assert_eq!(review.confirm(&prior,&legacy).unwrap(),legacy);
}
fn provider_registry_reload_allowed(worker:bool,recording:bool,membership_pending:bool,scope_pending:bool)->bool{
    !worker&&!recording&&!membership_pending&&!scope_pending
}
#[cfg(test)]
#[test]
fn provider_open_and_transition_preserve_pending_drafts(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let ctx=egui::Context::default();let mut s=Studio::default();
    assert!(s.can_open_saved_project());
    s.global_selected.insert("pending".into());s.global_selection_dirty=true;
    assert!(!s.can_open_saved_project());s.open_saved_project_dialog(&ctx);
    assert!(s.worker.is_none()&&s.status_error&&s.global_selected.contains("pending"));
    s.reset_provider_membership();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];s.reset_provider_membership();
    s.activate_inline_tree(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);
    assert!(!s.can_open_saved_project());s.open_saved_project_dialog(&ctx);
    assert!(s.worker.is_none()&&s.provider_scope_drafts_pending());
    s.select_saved_media(b);
    assert!(s.inline_cache.contains_key("tv")&&s.provider_scope_drafts_pending());
    s.activate_inline_tree(a);
    assert!(s.provider_scope_drafts_pending());
}
#[cfg(test)]
#[test]
fn detailed_scope_drafts_survive_close_and_block_transitions(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::Selected{roots:vec!["/tv".into()],parent_ids:vec![42]},mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];
    s.select_saved_media(a.clone());
    assert!(!s.detailed_scope_draft_pending());
    s.media_scope_roots="/tv\n/tv".into();s.media_scope_ids="42, 42".into();assert!(!s.detailed_scope_draft_pending());
    s.media_scope_open=true;s.media_scope_ids="invalid".into();s.media_scope_open=false;
    assert!(s.project_has_unsaved_work()&&!s.can_open_saved_project());
    s.open_saved_project_dialog(&egui::Context::default());
    assert!(s.worker.is_none()&&s.status_error);
    s.select_saved_media(b.clone());s.activate_inline_tree(b.clone());
    assert_eq!(s.media_instance,"tv");assert_eq!(s.media_scope_ids,"invalid");assert!(s.library_inline_id.is_none());
    s.project_path=Some(PathBuf::from("test.json.das"));s.project_revision=Some("revision".into());
    assert!(!s.saved_revision_change_allowed());assert!(!s.guard_project_save());
    s.discard_detailed_scope_draft();assert!(!s.detailed_scope_draft_pending());
    assert_eq!(s.media_scope_ids,"42");assert!(s.saved_revision_change_allowed());
    s.select_saved_media(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(7,None,false);
    assert!(s.detailed_scope_draft_pending());
    s.select_saved_media(a.clone());assert_eq!(s.media_instance,"music");
    s.discard_detailed_scope_draft();assert!(!s.project_has_unsaved_work());
    s.activate_inline_tree(a.clone());assert_eq!(s.library_inline_id.as_deref(),Some("tv"));
    assert_eq!(s.media_connections,vec![a,b]);
}
#[cfg(test)]
#[test]
fn pending_library_scope_summary_is_sorted_and_excludes_detailed_draft(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let make=|name:&str|ConnectionSettings{instance:name.into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let a=make("zeta");let b=make("alpha");let c=make("middle");
    s.media_connections=vec![a.clone(),b.clone(),c.clone()];
    for saved in [&a,&b]{s.activate_inline_tree(saved.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();}
    s.select_saved_media(c.clone());s.media_hierarchy.as_mut().unwrap().set_parent(3,None,false);
    assert!(s.detailed_scope_draft_pending());
    assert_eq!(s.pending_cached_scope_ids(),vec!["alpha".to_owned(),"zeta".to_owned()]);
    s.discard_cached_scope_draft("alpha");
    assert_eq!(s.pending_cached_scope_ids(),vec!["zeta".to_owned()]);
    assert!(s.detailed_scope_draft_pending());
    assert_eq!(s.media_connections,vec![a,b,c]);assert!(!s.dirty);
}
#[cfg(test)]
#[test]
fn cached_tree_edit_guard_tracks_pending_detailed_and_membership_drafts(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];
    s.activate_inline_tree(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();
    assert!(s.cached_tree_edits_allowed());
    s.select_saved_media(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(3,None,false);
    assert!(!s.cached_tree_edits_allowed());
    s.discard_detailed_scope_draft();
    assert!(s.cached_tree_edits_allowed()&&s.cached_scope_pending("music"));
    s.global_selection_dirty=true;assert!(!s.cached_tree_edits_allowed());
    s.reset_provider_membership();assert!(s.cached_tree_edits_allowed());
    assert_eq!(s.media_connections,vec![a,b]);assert!(!s.dirty);
}
#[cfg(test)]
#[test]
fn legacy_inspection_preserves_replacement_drafts_and_cached_browse(){
    use disc_archive::media::{ConnectionSettings,Scope,Service,HierarchyRules};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::Selected{roots:vec!["/tv".into()],parent_ids:vec![42]},mappings:vec![]};
    s.media_connections=vec![a.clone()];
    s.activate_inline_tree(a.clone());
    assert!(s.media_hierarchy.is_none());
    assert!(!s.inspect_inline_legacy_scope("other"));
    s.media_hierarchy=Some(HierarchyRules::new(false));
    assert!(!s.inspect_inline_legacy_scope("tv"));
    assert!(s.media_hierarchy.is_some());
    assert_eq!(s.library_inline_id.as_deref(),Some("tv"));
    s.discard_cached_scope_draft("tv");
    s.activate_inline_tree(a.clone());
    assert!(s.inspect_inline_legacy_scope("tv"));
    assert!(s.library_inline_id.is_none()&&s.inline_cache.contains_key("tv"));
    assert!(s.media_scope_open&&s.tab==13);
    assert_eq!(s.media_connections,vec![a]);assert!(!s.dirty);
}
#[cfg(test)]
#[test]
fn active_inline_discard_does_not_resurrect_scope_or_touch_other_provider(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];
    s.activate_inline_tree(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();
    s.activate_inline_tree(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(3,None,false);
    s.inline_expanded.insert("tv".into());s.picker_focus=Some("tv".into());
    s.discard_cached_scope_draft("tv");
    assert!(s.library_inline_id.is_none()&&!s.inline_cache.contains_key("tv"));
    assert!(!s.inline_expanded.contains("tv")&&s.picker_focus.is_none());
    assert!(s.cached_scope_pending("music"));
    s.stash_inline_tree();s.activate_inline_tree(a.clone());
    assert!(s.media_hierarchy.as_ref().unwrap().matches_scope(&a.scope));
    assert_eq!(s.media_connections,vec![a,b]);assert!(!s.dirty);
}
#[cfg(test)]
#[test]
fn conflicting_membership_discard_preserves_scope_and_project(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];
    s.activate_inline_tree(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();
    s.select_saved_media(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(3,None,false);
    let detailed=s.media_hierarchy.clone();
    s.reset_provider_membership();
    s.global_selected.remove("tv");s.global_whole.remove("tv");s.global_selected.insert("new".into());s.global_selection_dirty=true;
    assert!(s.apply_provider_membership().is_err());
    assert!(s.discard_conflicting_membership());
    assert!(!s.global_selection_dirty&&s.provider_membership_changes().is_empty());
    assert_eq!(s.media_hierarchy,detailed);assert!(s.detailed_scope_draft_pending());
    assert!(s.cached_scope_pending("music"));
    assert_eq!(s.media_connections,vec![a,b]);assert!(!s.dirty);
    assert!(!s.discard_conflicting_membership());
}
#[cfg(test)]
#[test]
fn conflicting_cached_scope_can_be_discarded_without_losing_detailed_draft(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![a.clone(),b.clone()];
    s.activate_inline_tree(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);s.stash_inline_tree();
    s.activate_inline_tree(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();
    s.select_saved_media(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(3,None,false);
    let detailed=s.media_hierarchy.clone();
    assert!(s.cached_scope_pending("TV")&&s.cached_scope_pending("music"));
    assert!(s.apply_provider_scope_drafts().is_err());
    assert!(s.discard_conflicting_cached_scope());
    assert!(!s.cached_scope_pending("tv")&&s.cached_scope_pending("music"));
    assert_eq!(s.media_hierarchy,detailed);assert!(s.detailed_scope_draft_pending());
    assert_eq!(s.media_connections,vec![a,b]);assert!(!s.dirty);
    assert!(!s.discard_conflicting_cached_scope());
    s.discard_detailed_scope_draft();assert!(!s.detailed_scope_draft_pending());
    assert!(s.provider_scope_drafts_pending());
}
#[cfg(test)]
#[test]
fn revision_changes_block_pending_provider_drafts(){
    use disc_archive::media::{ConnectionSettings,Scope,Service};
    let mut s=Studio::default();
    s.project_path=Some(PathBuf::from("test.json.das"));s.project_revision=Some("revision".into());
    assert!(s.saved_revision_change_allowed());
    s.global_selection_dirty=true;assert!(!s.saved_revision_change_allowed());
    s.reset_provider_membership();
    let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![c.clone()];s.reset_provider_membership();s.activate_inline_tree(c);
    s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);
    assert!(!s.saved_revision_change_allowed());s.stash_inline_tree();assert!(!s.saved_revision_change_allowed());
    s.discard_cached_scope_draft("tv");assert!(s.saved_revision_change_allowed());
    s.close_prompt=true;assert!(!s.saved_revision_change_allowed());
}
#[cfg(test)]
#[test]
fn provider_drafts_block_save_and_count_as_unsaved_work(){
    let ctx=egui::Context::default();
    let mut s=Studio::default();
    s.global_selected.insert("pending".into());s.global_whole.insert("pending".into());s.global_selection_dirty=true;
    assert!(!s.dirty&&s.project_has_unsaved_work());
    s.save_current_project(&ctx);assert!(s.status_error&&s.worker.is_none());
    s.save_project_dialog(&ctx);assert!(s.status_error&&s.worker.is_none());
    assert!(s.global_selection_dirty&&s.global_selected.contains("pending")&&s.global_whole.contains("pending"));
    s.dirty=true;s.autosave_due=Some(std::time::Instant::now());
    s.maybe_autosave(&ctx);assert!(s.autosave_due.is_none()&&s.worker.is_none());
    s.dirty=false;s.reset_provider_membership();assert!(!s.project_has_unsaved_work());
    let c=disc_archive::media::ConnectionSettings{instance:"tv".into(),service:disc_archive::media::Service::Sonarr,base_url:"https://example.invalid".into(),scope:disc_archive::media::Scope::All,mappings:vec![]};
    s.media_connections=vec![c.clone()];s.reset_provider_membership();s.activate_inline_tree(c);
    s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);
    assert!(s.project_has_unsaved_work());s.stash_inline_tree();assert!(s.project_has_unsaved_work());
    s.save_current_project(&ctx);assert!(s.worker.is_none()&&s.provider_scope_drafts_pending());
    s.discard_cached_scope_draft("tv");assert!(!s.project_has_unsaved_work());
}
#[cfg(test)]
#[test]
fn provider_registry_mutation_preserves_pending_work(){
    use disc_archive::media::{ConnectionSettings,Scope,Service,ServiceRegistry};
    let mut s=Studio::default();
    let prior=ServiceRegistry::default();
    s.global_registry=Some(prior.clone());
    s.global_selected.insert("pending".into());s.global_whole.insert("pending".into());s.global_selection_dirty=true;
    assert!(s.persist_global_registry(&prior,prior.clone()).unwrap_err().to_string().contains("provider drafts"));
    assert!(s.global_selection_dirty&&s.global_selected.contains("pending")&&s.global_whole.contains("pending"));
    s.reset_provider_membership();
    let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
    s.media_connections=vec![c.clone()];s.reset_provider_membership();s.activate_inline_tree(c.clone());
    s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);
    assert!(s.provider_scope_drafts_pending());
    assert!(s.persist_global_registry(&prior,prior.clone()).is_err());
    assert!(s.provider_scope_drafts_pending());assert_eq!(s.media_connections,vec![c]);assert!(!s.dirty);
    s.stash_inline_tree();s.discard_cached_scope_draft("tv");
    let (_tx,rx)=std::sync::mpsc::channel();s.worker=Some(rx);
    assert!(s.persist_global_registry(&prior,prior.clone()).is_err());
    assert!(s.global_registry.as_ref().unwrap().services.is_empty());
}
#[cfg(test)]
#[test]
fn provider_registry_reload_preserves_pending_work(){
    // Exercise the actual action boundary without touching the registry disk.
    let mut studio=Studio::default();
    studio.global_selected.insert("pending-provider".into());
    studio.global_whole.insert("pending-provider".into());
    studio.global_selection_dirty=true;
    studio.reload_global_registry();
    assert!(!studio.global_registry_attempted);
    assert!(studio.global_selection_dirty);
    assert!(studio.global_selected.contains("pending-provider"));
    assert!(studio.global_whole.contains("pending-provider"));
    assert!(studio.status_error);
    for mask in 0..16{
        assert_eq!(provider_registry_reload_allowed(mask&1!=0,mask&2!=0,mask&4!=0,mask&8!=0),mask==0);
    }
}
fn workspace_scroll_reset(last:Option<usize>,next:usize)->bool{last!=Some(next)}
#[cfg(test)]
#[test]
fn workspace_transition_and_appearance_are_project_independent(){
    assert!(workspace_scroll_reset(None,0));assert!(!workspace_scroll_reset(Some(0),0));
    assert!(workspace_scroll_reset(Some(0),1));assert!(workspace_scroll_reset(Some(1),0));assert!(workspace_scroll_reset(Some(1),14));
    let ctx=egui::Context::default();let studio=Studio::default();
    for appearance in Appearance::ALL{apply_theme(&ctx,appearance);assert_eq!(current_appearance(&ctx),appearance);assert!(studio.project_path.is_none()&&!studio.dirty);}
}
fn named_image_reference_count(disc:&disc_archive::Disc,images:&[PathBuf])->usize{
    let expected=format!("{}.iso",disc.label);
    images.iter().filter(|p|p.file_name().and_then(|n|n.to_str()).is_some_and(|n|n.eq_ignore_ascii_case(&expected))).count()
}
#[cfg(test)]
fn has_named_image_reference(disc:&disc_archive::Disc,images:&[PathBuf])->bool{named_image_reference_count(disc,images)==1}
// Readiness is a worker snapshot of the saved revision, not current payload evidence.
fn checked_image_associations(dirty:bool,readiness:Option<&Result<batch::Readiness,String>>)->std::collections::BTreeMap<usize,(String,bool)>{
    if dirty{return Default::default();}
    let Some(Ok(list))=readiness else{return Default::default();};
    list.discs.iter().map(|d|(d.number,(if d.request.is_some(){"Manifest and receipt matched at check; verify content before use".into()}else{d.status.clone()},d.request.is_some()))).collect()
}
#[cfg(test)]
#[test]
fn image_association_guidance_requires_checked_saved_metadata(){
    let request=batch::Request{recorder:String::new(),image:"arbitrary-name.iso".into(),manifest:"arbitrary-name.json.dam".into(),sha256:"a".repeat(64)};
    let snapshot=Ok(batch::Readiness{discs:vec![batch::ReadyDisc{number:1,label:"DISC_001".into(),files:1,status:"Ready - saved metadata matches".into(),request:Some(request)},batch::ReadyDisc{number:2,label:"DISC_002".into(),files:1,status:"Attention - multiple matching images".into(),request:None}],unavailable_images:1});
    let checked=checked_image_associations(false,Some(&snapshot));
    assert!(checked[&1].1&&!checked[&2].1);assert!(checked[&1].0.contains("verify content"));
    assert!(checked_image_associations(true,Some(&snapshot)).is_empty());
    assert!(checked_image_associations(false,None).is_empty());
}
#[cfg(test)]
#[test]
fn named_image_reference_guidance_does_not_require_live_files(){
    let entries=vec![disc_archive::Entry{source:"fixture.bin".into(),archive:"fixture.bin".into(),bytes:54,sha256:None}];
    let plan=plan_mixed(&entries,&[700_000_000],50_000_000,Strategy::Hybrid).unwrap();
    let disc=&plan.discs[0];
    assert!(!has_named_image_reference(disc,&[]));
    assert!(!has_named_image_reference(disc,&[PathBuf::from("other.iso")]));
    assert!(has_named_image_reference(disc,&[PathBuf::from(format!("{}.ISO",disc.label.to_lowercase()))]));
    let duplicates=vec![PathBuf::from("a").join(format!("{}.iso",disc.label)),PathBuf::from("b").join(format!("{}.iso",disc.label))];
    assert_eq!(named_image_reference_count(disc,&duplicates),2);assert!(!has_named_image_reference(disc,&duplicates));
    // Ambiguous names never suppress the next preparation recommendation.
}
fn navigation_width(screen_width:f32)->f32{
    if screen_width<950.0{170.0}else{208.0}
}
fn catalog_status_label(status:&str)->&'static str{
    match status{
        "planned"=>"Planned assignment; not proof of writing",
        "unassigned"=>"Unassigned",
        "content_verified_at_import"=>"Historical content verification recorded",
        _=>"Unknown catalog status",
    }
}
#[cfg(test)]
#[test]
fn catalog_state_and_layout_safety(){
    let mut s=Studio::default();
    s.catalog_query=Some(("previous".into(),Some(1)));s.catalog_offset=100;s.catalog_has_next=true;
    s.clear_catalog_results();
    assert!(s.catalog_query.is_none()&&s.catalog_rows.is_empty()&&!s.catalog_has_next&&s.catalog_offset==0);
    assert_eq!(catalog_status_label("planned"),"Planned assignment; not proof of writing");
    assert_eq!(catalog_status_label("content_verified_at_import"),"Historical content verification recorded");
    assert_eq!(catalog_status_label("unknown"),"Unknown catalog status");
    assert!(navigation_width(800.)<navigation_width(1200.));
    assert!(s.project_path.is_none());
}
fn job_display_status(state:&str,verification:Option<&str>,reconciled:bool)->&'static str{
    match state{
        "written_unverified"=>match verification{
            Some("content_verified")=>"Written; historical content verification passed",
            Some("verification_failed")=>"Written; latest readback failed",
            _=>"Written; physical verification pending",
        },
        "in_progress"|"outcome_unknown" if reconciled=>"Uncertain outcome; operator reconciled",
        "in_progress"=>"In progress or interrupted; inspect",
        "outcome_unknown"=>"Unknown outcome; inspect before retry",
        _=>"Unknown state; inspect journal",
    }
}
#[cfg(test)]
#[test]
fn media_monitor_preserves_plan_on_invalid_media(){
    let entries=vec![disc_archive::Entry{source:"fixture.mkv".into(),archive:"fixture.mkv".into(),bytes:20480,sha256:None}];
    let mut studio=Studio::default();
    let mut p=plan_mixed(&entries,&[100_000_000],50_000_000,Strategy::Hybrid).unwrap();
    editing::set_lock(&mut p,1,true).unwrap();
    studio.plan=Some(p);
    let old=serde_json::to_value(studio.plan.as_ref().unwrap()).unwrap();
    let empty=disc_archive::optical::Discovery{recorders:vec![],errors:vec![]};
    studio.apply_monitored_media(empty,Err("No medium".into()));
    assert_eq!(serde_json::to_value(studio.plan.as_ref().unwrap()).unwrap(),old);
    assert!(studio.auto_replan_allowed());
    studio.image_path=Some("existing.iso".into());
    assert!(!studio.auto_replan_allowed());
    assert!(!studio.follow_media&&!studio.auto_replan_media);
    let mut studio=Studio::default();
    studio.apply_monitored_media(disc_archive::optical::Discovery{recorders:vec![],errors:vec![]},Ok(Some((4_096_000_000,None))));
    assert_eq!(studio.capacities,"4096000000");
    assert!(studio.dirty);
    assert!(studio.plan.is_none());
}
#[cfg(test)]
#[test]
fn optical_workspace_status_and_refresh_safety(){
    assert_eq!(job_display_status("written_unverified",None,false),"Written; physical verification pending");
    assert_eq!(job_display_status("written_unverified",Some("content_verified"),false),"Written; historical content verification passed");
    assert_eq!(job_display_status("written_unverified",Some("verification_failed"),false),"Written; latest readback failed");
    assert_eq!(job_display_status("outcome_unknown",Some("content_verified"),true),"Uncertain outcome; operator reconciled");
    let mut s=Studio::default();
    s.burn_confirm=true;
    s.burn_previews.push(disc_archive::optical::BurnPreview{recorder_id:"fixture".into(),image_bytes:2048,image_sha256:"a".repeat(64),media_type:"BD-R".into(),free_bytes:4096,verified_files:1});
    s.invalidate_burn_preview();
    assert!(!s.burn_confirm&&s.burn_previews.is_empty());
}
fn strategy_label(mode:Strategy)->&'static str{
    match mode{Strategy::Sequential=>"Sequential order",Strategy::Folder=>"Keep folders together",Strategy::Maximum=>"Maximum utilization",Strategy::Hybrid=>"Balanced (hybrid)"}
}
fn strategy_description(mode:Strategy)->&'static str{
    match mode{Strategy::Sequential=>"Natural file order.",Strategy::Folder=>"Prefer keeping folder groups together.",Strategy::Maximum=>"Prioritize filling available disc capacity.",Strategy::Hybrid=>"Balance related files and capacity utilization."}
}
fn utilization(used:u128,capacity:u128)->f32{
    if capacity==0{0.0}else{(used as f64/capacity as f64).clamp(0.0,1.0) as f32}
}
fn archive_folder(path:&str)->&str{path.rsplit_once('/').map(|(folder,_)|folder).unwrap_or("")}
fn folder_counts(entries:&[disc_archive::Entry])->std::collections::BTreeMap<&str,usize>{
    let mut result=std::collections::BTreeMap::new();
    for f in entries{*result.entry(archive_folder(&f.archive)).or_insert(0)+=1;}
    result
}
#[cfg(test)]
#[test]
fn planner_folder_and_capacity_display(){
    let entries=["root.bin","Series/A/1.mkv","Series/A/2.mkv","Series/B/1.mkv"].map(|path|disc_archive::Entry{source:path.into(),archive:path.into(),bytes:1,sha256:None});
    let folders=folder_counts(&entries);
    assert_eq!(folders.get(""),Some(&1));
    assert_eq!(folders.get("Series/A"),Some(&2));
    assert_eq!(folders.get("Series/B"),Some(&1));
    assert_eq!(folders.values().sum::<usize>(),entries.len());
    assert_eq!(utilization(0,0),0.0);
    assert_eq!(utilization(50,100),0.5);
    assert_eq!(utilization(101,100),1.0);
}
const NAVIGATION:&[(&str,&[(usize,&str)])]=&[
    ("ARCHIVE WORKFLOW",&[(11,"Overview"),(0,"Library / sources"),(1,"Disc planner"),(7,"Create images"),(10,"Burn discs"),(9,"Burn journal & verify"),(6,"Archive catalog")]),
    ("REVIEW & TOOLS",&[(13,"Media review"),(4,"Duplicate review"),(2,"Compare strategies"),(8,"Optical drives")]),
    ("PROJECT OPTIONS",&[(12,"Project storage")]),
];
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Appearance{Dark,Light,StormforgedDark,StormforgedLight}
impl Appearance{
    const ALL:[Self;4]=[Self::Dark,Self::Light,Self::StormforgedDark,Self::StormforgedLight];
    fn name(self)->&'static str{match self{Self::Dark=>"Dark",Self::Light=>"Light",Self::StormforgedDark=>"Stormforged Dark",Self::StormforgedLight=>"Stormforged Light"}}
    fn dark(self)->bool{matches!(self,Self::Dark|Self::StormforgedDark)}
    fn accent(self)->egui::Color32{let rgb=egui::Color32::from_rgb;match self{
        Self::Dark=>rgb(93,190,255),Self::Light=>rgb(0,92,166),
        Self::StormforgedDark=>rgb(191,160,255),Self::StormforgedLight=>rgb(92,42,151)}}
    fn primary(self)->egui::Color32{let rgb=egui::Color32::from_rgb;match self{
        Self::Dark|Self::Light=>rgb(0,103,181),Self::StormforgedDark=>rgb(105,57,178),Self::StormforgedLight=>rgb(91,46,151)}}
    fn chrome(self)->egui::Color32{let rgb=egui::Color32::from_rgb;match self{
        Self::Dark=>rgb(19,25,35),Self::Light=>rgb(227,234,244),
        Self::StormforgedDark=>rgb(22,19,37),Self::StormforgedLight=>rgb(230,224,240)}}
}
fn current_appearance(ctx:&egui::Context)->Appearance{
    ctx.data(|d|d.get_temp(egui::Id::new("studio_appearance_mode"))).unwrap_or(Appearance::Dark)
}
fn accent(ui:&egui::Ui)->egui::Color32{current_appearance(ui.ctx()).accent()}
fn tile_columns(width:f32)->usize{
    if width>=900.0{3}else if width>=560.0{2}else{1}
}
fn primary_button<'a>(ui:&egui::Ui,label:&'a str)->egui::Button<'a>{
    egui::Button::new(egui::RichText::new(label).strong().color(egui::Color32::WHITE))
        .fill(current_appearance(ui.ctx()).primary())
}
fn workspace_heading(ui:&mut egui::Ui,section:&str,title:&str,description:&str){
    ui.label(egui::RichText::new(section).color(accent(ui)).small().strong());
    ui.label(egui::RichText::new(title).size(29.0).strong());
    ui.label(description);
    ui.add_space(12.0);
}
fn studio_card<R>(ui:&mut egui::Ui,contents:impl FnOnce(&mut egui::Ui)->R)->egui::InnerResponse<R>{
    let visuals=ui.visuals();
    egui::Frame::new().fill(visuals.faint_bg_color)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(14))
        .show(ui,|ui|{
            ui.set_min_width(ui.available_width().max(0.0));
            contents(ui)
        })
}
fn chrome_frame(ctx:&egui::Context)->egui::Frame{
    let style=ctx.style();
    let fill=current_appearance(ctx).chrome();
    egui::Frame::side_top_panel(&style).fill(fill).inner_margin(egui::Margin::same(12))
}
fn apply_theme(ctx:&egui::Context,appearance:Appearance){
    let dark=appearance.dark();
    ctx.data_mut(|d|d.insert_temp(egui::Id::new("studio_appearance_mode"),appearance));
    let theme=if dark{egui::Theme::Dark}else{egui::Theme::Light};
    let mut style=(*ctx.style_of(theme)).clone();
    let rgb=egui::Color32::from_rgb;
    let mut v=if dark{egui::Visuals::dark()}else{egui::Visuals::light()};
    let (surface,card,input,border,text,control,hover,active,selected)=match appearance{
        Appearance::Dark=>(rgb(12,17,25),rgb(29,39,53),rgb(16,23,33),rgb(61,78,98),rgb(237,243,250),rgb(42,55,73),rgb(53,76,101),rgb(31,102,164),rgb(23,83,138)),
        Appearance::Light=>(rgb(240,245,251),rgb(255,255,255),rgb(247,250,254),rgb(163,180,201),rgb(22,39,60),rgb(218,228,241),rgb(199,222,244),rgb(170,207,242),rgb(184,218,250)),
        Appearance::StormforgedDark=>(rgb(13,11,24),rgb(29,25,47),rgb(19,16,33),rgb(102,85,142),rgb(240,234,250),rgb(46,38,69),rgb(63,48,94),rgb(88,54,145),rgb(70,42,118)),
        Appearance::StormforgedLight=>(rgb(246,243,250),rgb(255,253,255),rgb(250,247,253),rgb(170,153,194),rgb(42,28,61),rgb(230,222,241),rgb(216,200,240),rgb(201,181,232),rgb(215,197,244)),
    };
    v.hyperlink_color=appearance.accent();
    v.panel_fill=surface;v.window_fill=card;v.faint_bg_color=card;v.extreme_bg_color=input;
    v.window_stroke=egui::Stroke::new(1.0_f32,border);
    v.selection.bg_fill=selected;v.selection.stroke=egui::Stroke::new(1.0_f32,text);
    v.widgets.noninteractive.bg_stroke=egui::Stroke::new(1.0_f32,border);
    v.widgets.noninteractive.fg_stroke=egui::Stroke::new(1.0_f32,text);
    for (widget,fill) in [(&mut v.widgets.inactive,control),(&mut v.widgets.hovered,hover),(&mut v.widgets.active,active),(&mut v.widgets.open,hover)]{
        widget.bg_fill=fill;widget.weak_bg_fill=fill;
        widget.bg_stroke=egui::Stroke::new(1.0_f32,border);
        widget.fg_stroke=egui::Stroke::new(1.0_f32,text);
        widget.corner_radius=egui::CornerRadius::same(6);
    }
    v.window_corner_radius=egui::CornerRadius::same(8);
    v.menu_corner_radius=egui::CornerRadius::same(6);
    style.visuals=v;
    style.spacing.item_spacing=egui::vec2(10.0,8.0);
    style.spacing.button_padding=egui::vec2(12.0,7.0);
    style.spacing.interact_size=egui::vec2(40.0,30.0);
    for (kind,size) in [(egui::TextStyle::Body,15.0),(egui::TextStyle::Button,15.0),(egui::TextStyle::Heading,21.0),(egui::TextStyle::Small,12.0)]{
        style.text_styles.insert(kind,egui::FontId::proportional(size));
    }
    ctx.set_style_of(theme,style);
    ctx.set_theme(theme);
}
#[cfg(test)]
#[test]
fn studio_palette_and_responsive_tiles(){
    assert_eq!(tile_columns(480.0),1);
    assert_eq!(tile_columns(650.0),2);
    assert_eq!(tile_columns(1100.0),3);
    let ctx=egui::Context::default();
    for appearance in Appearance::ALL.into_iter().chain([Appearance::Dark]){
        apply_theme(&ctx,appearance);
        let dark=appearance.dark();
        assert_eq!(current_appearance(&ctx),appearance);
        let _=ctx.run(egui::RawInput::default(),|ctx|{
            assert_eq!(ctx.style().visuals.dark_mode,dark);
            assert_ne!(ctx.style().visuals.panel_fill,ctx.style().visuals.faint_bg_color);
            assert_eq!(ctx.style().text_styles[&egui::TextStyle::Body].size,15.0);
        });
    }
}
#[cfg(test)]
#[test]
fn wizard_draft_cancel_preserves_existing_project_and_validates_final_fields(){
    let mut s=Studio::default();s.project_name="Existing".into();
    assert!(s.begin_project_wizard());
    let draft=s.wizard.as_mut().unwrap();
    assert!(draft.wizard_project().is_err());
    draft.sources.push(PathBuf::from(r"C:\fixture"));draft.project_name="New archive".into();
    draft.extensions="mkv, flac".into();draft.hash=true;draft.strategy=Strategy::Folder;
    let p=draft.wizard_project().unwrap();
    assert_eq!(p.name,"New archive");assert_eq!(p.extensions,vec!["mkv","flac"]);assert!(p.hash);assert_eq!(p.strategy,Strategy::Folder);
    s.wizard=None;
    assert_eq!(s.project_name,"Existing");assert!(s.sources.is_empty());assert!(!s.dirty);assert!(s.worker.is_none());
    s.dirty=true;assert!(!s.begin_project_wizard());
}
#[cfg(test)]
#[test]
fn wizard_registry_sync_preserves_parent_and_draft_selection_boundaries(){
    use disc_archive::media::{ServiceRegistry,ConnectionSettings,RegisteredService,Service,Scope};
    let mut s=Studio::default();s.project_name="Existing".into();
    s.global_registry=Some(ServiceRegistry::default());
    s.global_registry_attempted=true;
    assert!(s.begin_project_wizard());
    let mut draft=s.wizard.take().unwrap();
    let c=ConnectionSettings{instance:"new_music".into(),service:Service::Lidarr,base_url:"https://localhost:8686".into(),mappings:vec![],scope:Scope::All};
    let mut next=ServiceRegistry::default();
    next.upsert(RegisteredService::from_connection(&c),false).unwrap();
    draft.global_registry=Some(next.clone());
    draft.global_registry_attempted=true;
    draft.project_name="Draft".into();
    draft.media_connections.push(c.clone());
    s.sync_wizard_registry(&draft);
    assert_eq!(s.global_registry.as_ref(),Some(&next));
    assert!(s.media_connections.is_empty());
    assert_eq!(s.project_name,"Existing");
    assert!(!s.dirty);
    // Cancellation leaves shared settings available, not the draft project.
    drop(draft);
    assert!(s.begin_project_wizard());
    let again=s.wizard.as_ref().unwrap();
    assert_eq!(again.global_registry.as_ref(),Some(&next));
    assert!(again.media_connections.is_empty());
    assert!(again.global_selected.is_empty());
}
#[cfg(test)]
#[test]
fn mixed_case_provider_revert_preserves_nested_scope_and_other_membership(){
    use disc_archive::media::{ConnectionSettings,HierarchyRules,Service,Scope};
    let mut s=Studio::default();
    let mut rules=HierarchyRules::new(false);
    rules.set_parent(7,Some("/tv/show"),true);
    rules.set_path(7,"/tv/show/season2",false);
    let tv=ConnectionSettings{instance:"TV".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),mappings:vec![],scope:Scope::Hierarchy(rules)};
    s.media_connections.push(tv.clone());
    s.reset_provider_membership();
    s.global_selected.remove("tv");
    s.global_selected.insert("music".into());s.global_whole.insert("music".into());
    s.global_selection_dirty=true;
    s.revert_provider_membership("TV");
    assert!(s.global_selected.contains("tv"));
    assert!(!s.global_selected.contains("TV"));
    assert!(!s.global_whole.contains("tv"));
    assert!(s.global_whole.contains("music"));
    assert_eq!(s.provider_membership_changes(),vec![("music".into(),"Add entire service")]);
    assert_eq!(s.media_connections,vec![tv]);
}
#[test]
fn wizard_nested_provider_scopes_roundtrip_without_implicit_new_services(){
    use disc_archive::media::{ConnectionSettings,HierarchyRules,RegisteredService,ServiceRegistry,Service,Scope,HttpTrust};
    let root=tempfile::tempdir().unwrap();
    let path=root.path().join("nested.json.das");
    let mut parent=Studio::default();
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::All};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),mappings:vec![],scope:Scope::All};
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&a),false).unwrap();
    registry.upsert(RegisteredService::from_connection(&b),false).unwrap();
    parent.global_registry=Some(registry.clone());parent.global_registry_attempted=true;
    assert!(parent.begin_project_wizard());
    let draft=parent.wizard.as_mut().unwrap();
    draft.project_name="Nested selection".into();
    draft.media_connections=vec![a.clone(),b.clone()];
    draft.media_http_trust=vec![HttpTrust::for_connection(&a)];
    draft.reset_provider_membership();
    draft.activate_inline_tree(a.clone());
    let rules=draft.media_hierarchy.as_mut().unwrap();
    rules.set_root("/tv",false,&[]);
    rules.set_parent(7,Some("/tv/show"),true);
    rules.set_path(7,"/tv/show/season2",false);
    rules.set_path(7,"/tv/show/season2/special",true);
    draft.stash_inline_tree();
    draft.activate_inline_tree(b.clone());
    let mut music=HierarchyRules::new(false);
    music.set_parent(7,Some("/music/artist"),true);
    music.set_path(7,"/music/artist/bonus",false);
    draft.media_hierarchy=Some(music);
    draft.stash_inline_tree();
    assert!(draft.wizard_project().is_err(),"unapplied selections must block creation");
    assert_eq!(draft.apply_provider_scope_drafts().unwrap(),2);
    assert!(draft.global_whole.is_empty(),"nested scopes must not retain whole-service indicators");
    assert!(draft.provider_membership_changes().is_empty(),"scope application must not propose widening saved selections");
    assert_eq!(draft.global_selected.len(),2);
    let p=draft.wizard_project().unwrap();
    disc_archive::project::create_managed_from_selection(&path,&p).unwrap();
    let (saved,revision)=disc_archive::project::load_revision(&path).unwrap();
    assert_eq!(saved.media_connections,p.media_connections);
    assert_eq!(saved.media_http_trust,p.media_http_trust);
    let Scope::Hierarchy(tv)=&saved.media_connections[0].scope else{panic!("TV hierarchy lost")};
    let Scope::Hierarchy(music)=&saved.media_connections[1].scope else{panic!("Music hierarchy lost")};
    assert!(!tv.path_selected(99,"/tv/unloaded/file.mkv"));
    assert!(tv.path_selected(7,"/tv/show/unloaded/file.mkv"));
    assert!(!tv.path_selected(7,"/tv/show/season2/unloaded.mkv"));
    assert!(tv.path_selected(7,"/tv/show/season2/special/unloaded.mkv"));
    assert!(music.path_selected(7,"/music/artist/unloaded.flac"));
    assert!(!music.path_selected(7,"/music/artist/bonus/unloaded.flac"));
    assert!(!music.path_selected(99,"/music/other/unloaded.flac"));
    let extra=ConnectionSettings{instance:"movies".into(),service:Service::Radarr,base_url:"https://example.invalid".into(),mappings:vec![],scope:Scope::All};
    registry.upsert(RegisteredService::from_connection(&extra),false).unwrap();
    let mut reopened=Studio::default();
    reopened.global_registry=Some(registry);
    reopened.global_registry_attempted=true;
    // Exercise the actual open event, not a reconstructed approximation.
    // Seed stale workspace selection state to prove the event resets it.
    reopened.media_connections=vec![extra.clone()];
    reopened.reset_provider_membership();
    reopened.global_selected.insert("stale".into());
    reopened.global_selection_dirty=true;
    reopened.activate_inline_tree(extra);
    let before=std::fs::read(&path).unwrap();
    reopened.apply_work(open_project_work(path.clone()).unwrap());
    assert_eq!(reopened.project_path.as_ref(),Some(&path));
    assert_eq!(reopened.project_revision.as_ref(),Some(&revision));
    assert_eq!(reopened.project_name,"Nested selection");
    assert_eq!(reopened.media_http_trust,saved.media_http_trust);
    assert_eq!(reopened.global_selected,["tv".to_owned(),"music".to_owned()].into_iter().collect());
    assert!(reopened.global_whole.is_empty());
    assert!(reopened.inline_cache.is_empty());
    assert!(reopened.library_inline_id.is_none());
    assert!(!reopened.provider_scope_drafts_pending());
    assert!(!reopened.dirty&&reopened.worker.is_none());
    assert!(reopened.inventory.is_none()&&reopened.plan.is_none());
    assert_eq!(std::fs::read(&path).unwrap(),before);
    assert!(!reopened.global_selected.contains("movies"));
    assert!(!reopened.global_selection_dirty);
    assert_eq!(reopened.media_connections,saved.media_connections);
    // Re-enter each inline provider tree from the actual reopened snapshot.
    // Identical parent IDs retain separate per-provider policies.
    for c in &saved.media_connections{
        reopened.activate_inline_tree(c.clone());
        assert!(reopened.media_hierarchy.as_ref().unwrap().matches_scope(&c.scope));
        reopened.stash_inline_tree();
    }
    assert!(!reopened.provider_scope_drafts_pending());
    assert_eq!(reopened.apply_provider_scope_drafts().unwrap(),0);
    assert_eq!(std::fs::read(&path).unwrap(),before);
    let (again,actual)=disc_archive::project::load_revision(&path).unwrap();
    assert_eq!(actual,revision);
    assert_eq!(again.media_connections,saved.media_connections);
    assert!(parent.media_connections.is_empty());
}
#[cfg(test)]
#[test]
fn wizard_save_failure_retains_draft_and_existing_project(){
    let mut s=Studio::default();s.project_name="Existing".into();assert!(s.begin_project_wizard());
    s.wizard.as_mut().unwrap().project_name="Retry me".into();s.wizard_saving=true;
    let(tx,rx)=mpsc::channel();s.worker=Some(rx);tx.send(Work::Error("fixture save failure".into())).unwrap();s.poll();
    assert!(!s.wizard_saving);assert_eq!(s.project_name,"Existing");
    let draft=s.wizard.as_ref().unwrap();assert_eq!(draft.project_name,"Retry me");assert!(draft.status_error);
}
#[cfg(test)]
#[test]
fn navigation_preserves_every_workspace(){
    let mut ids:Vec<_>=NAVIGATION.iter().flat_map(|(_,pages)|pages.iter().map(|(id,_)|*id)).collect();
    ids.sort_unstable();
    assert_eq!(ids,vec![0,1,2,4,6,7,8,9,10,11,12,13]);
    assert_eq!(Studio::default().tab,11);
}
fn studio_icon()->egui::IconData{
    egui::IconData{rgba:include_bytes!(concat!(env!("OUT_DIR"),"/studio.rgba")).to_vec(),width:64,height:64}
}
#[cfg(test)]
#[test]
fn generated_icon_has_expected_dimensions_and_ico_entries(){
    let icon=studio_icon();
    assert_eq!((icon.width,icon.height,icon.rgba.len()),(64,64,64*64*4));
    let ico=include_bytes!(concat!(env!("OUT_DIR"),"/studio.ico"));
    assert_eq!(&ico[..6],&[0,0,1,0,5,0]);
    for (i,size) in [16u8,24,32,48,64].into_iter().enumerate(){
        assert_eq!(ico[6+i*16],size);
        assert_eq!(ico[7+i*16],size);
    }
}
fn main()->eframe::Result<()>{
    eframe::run_native("Disc Archive Studio",eframe::NativeOptions{viewport:egui::ViewportBuilder::default().with_inner_size([1200.,850.]).with_min_inner_size([800.,600.]).with_icon(std::sync::Arc::new(studio_icon())),..Default::default()},Box::new(|cc|{apply_theme(&cc.egui_ctx,Appearance::Dark);Ok(Box::<Studio>::default())}))
}

 // A count match alone is not authorization: bind every displayed preview to its target and checksum.
fn batch_preview_matches(requests:&[disc_archive::batch::Request],previews:&[disc_archive::optical::BurnPreview])->bool{
    !requests.is_empty() && requests.len()==previews.len() &&
    requests.iter().zip(previews).all(|(r,p)|r.recorder==p.recorder_id && r.sha256.eq_ignore_ascii_case(&p.image_sha256))
}
#[cfg(test)]
mod authorization_tests {
    use super::*;
    #[test]
    fn preview_must_match_target_and_checksum(){
        let mut r=disc_archive::batch::Request{recorder:"A".into(),image:PathBuf::new(),manifest:PathBuf::new(),sha256:"a".repeat(64)};
        let p=disc_archive::optical::BurnPreview{recorder_id:"A".into(),image_bytes:2048,image_sha256:"A".repeat(64),media_type:"BD-R".into(),free_bytes:4096,verified_files:1};
        assert!(batch_preview_matches(std::slice::from_ref(&r),std::slice::from_ref(&p)));
        r.recorder="B".into();
        assert!(!batch_preview_matches(std::slice::from_ref(&r),std::slice::from_ref(&p)));
        r.recorder="A".into();r.sha256="b".repeat(64);
        assert!(!batch_preview_matches(std::slice::from_ref(&r),std::slice::from_ref(&p)));
        assert!(!batch_preview_matches(&[],&[]));
        assert!(!batch_preview_matches(std::slice::from_ref(&r),&[]));
    }
}

#[cfg(test)]
mod source_workflow_tests{
    use super::*;
    #[test]
    fn source_change_invalidates_inventory_without_erasing_it(){
        let mut s=Studio::default();
        s.inventory=Some(Inventory{files:vec![disc_archive::Entry{source:"fixture.mkv".into(),archive:"fixture.mkv".into(),bytes:10,sha256:None}],..Default::default()});
        assert!(s.inventory_ready());
        s.add("new-source".into());
        assert!(s.dirty&&s.inventory_stale&&!s.inventory_ready());
        assert_eq!(s.inventory.as_ref().unwrap().files.len(),1);
        assert!(s.snapshot().is_err());
        s.inventory_stale=false;
        assert!(s.inventory_ready());
    }
    #[test]
    fn existing_plan_blocks_source_addition(){
        let mut s=Studio::default();
        s.plan=Some(plan_mixed(&[],&[100000000],0,Strategy::Hybrid).unwrap());
        s.add("unexpected-source".into());
        assert!(s.sources.is_empty());
        assert!(!s.dirty);
    }
}

#[cfg(test)]
mod redesigned_workspace_smoke_tests{
    use super::*;
    #[test]
    fn every_workspace_renders_at_supported_sizes_in_all_four_themes(){
        let entries=vec![
            disc_archive::Entry{source:"fixture/episode 01.mkv".into(),archive:"Series/episode 01.mkv".into(),bytes:20480,sha256:Some("a".repeat(64))},
            disc_archive::Entry{source:"fixture/episode 02.mkv".into(),archive:"Series/episode 02.mkv".into(),bytes:20480,sha256:Some("a".repeat(64))},
        ];
        let fixture_plan=plan_mixed(&entries,&[100_000_000],50_000_000,Strategy::Hybrid).unwrap();
        let mut pages:Vec<_>=NAVIGATION.iter().flat_map(|(_,pages)|pages.iter().map(|(id,_)|*id)).collect();
        pages.extend([3,5]);
        for appearance in Appearance::ALL{
            let dark=appearance.dark();
            for width in [800.,1200.,1600.]{
                for populated in [false,true]{
                    for &tab in &pages{
                        let ctx=egui::Context::default();
                        apply_theme(&ctx,appearance);
                        let mut studio=Studio::default();
                        studio.tab=tab;studio.settings_open=true;
                        if populated{
                            studio.sources=vec!["fixture".into()];
                            studio.inventory=Some(Inventory{files:entries.clone(),..Default::default()});
                            studio.plan=Some(fixture_plan.clone());
                            studio.selected=fixture_plan.discs.first().map(|d|d.number);
                            studio.comparison=editing::compare(&entries,&[100_000_000],50_000_000).unwrap();
                            studio.duplicate_groups=vec![entries.iter().map(|e|e.archive.clone()).collect()];
                        }
                        if populated&&tab==0{
                            use disc_archive::media::{ConnectionSettings,Scope,Service};
                            let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
                            studio.plan=None;studio.media_connections=vec![c.clone()];studio.project_revision=Some("fixture-revision".into());
                            studio.combined_hold=Some(disc_archive::media_append::CombinedHold{revision:"fixture-revision".into(),rows:vec![disc_archive::media_append::ReviewHold{selection:disc_archive::media_append::Selection{settings:c,observation_id:1,file_id:1},parent_id:1,remote_path:format!("/library/{}/episode.mkv","long-directory/".repeat(12)),bytes:42,local_duplicates:0,media_duplicates:0,evidence:None,scope_issue:Some("Unmapped: review provider path mappings".into())}]});
                        }
                        // No input events, native dialogs, or physical hardware.
                        for _ in 0..2{
                            let input=egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(width,600.))),..Default::default()};
                            let output=ctx.run(input,|ctx|studio.render(ctx));
                            assert!(!output.shapes.is_empty(),"Empty UI on workspace {tab}, width {width}, dark {dark}");
                            assert_eq!(studio.tab,tab);
                            assert!(studio.worker.is_none(),"Idle render initiated work");
                            assert!(!studio.burn_confirm&&!studio.verify_confirm&&!studio.reconcile_confirm);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn initial_mixed_empty_local_inventory_and_cached_drafts_are_distinct(){
        let mut s=Studio::default();s.sources=vec!["empty".into()];
        assert!(!s.mixed_local_ready());
        s.inventory=Some(Inventory::default());assert!(s.mixed_local_ready());assert!(!s.inventory_ready());
        s.inventory_stale=true;assert!(!s.mixed_local_ready());
        s.inventory_stale=false;
        let c=disc_archive::media::ConnectionSettings{instance:"tv".into(),service:disc_archive::media::Service::Sonarr,base_url:"https://example.invalid".into(),scope:disc_archive::media::Scope::All,mappings:vec![]};
        s.media_connections=vec![c.clone()];s.activate_inline_tree(c);
        s.media_hierarchy.as_mut().unwrap().set_parent(1,Some("/tv"),false);
        s.stash_inline_tree();
        assert!(s.inline_expanded.is_empty());assert!(s.provider_scope_drafts_pending());assert!(s.initial_source_drafts_pending());
        s.inline_cache.clear();assert!(!s.provider_scope_drafts_pending());
    }
    // Isolate actual Studio project reload and idle rendering from the
    // parallel GUI tests. This is not a GPU/native window memory measure.
    #[cfg(windows)]
    fn gui_memory_sample(stage:&str){gui_process_memory_sample("GUI_RELOAD_MEMORY",stage);}
    #[cfg(windows)]
    fn gui_process_memory_sample(marker:&str,stage:&str){
        #[repr(C)]
        struct Counters{cb:u32,faults:u32,peak_working:usize,working:usize,peak_paged:usize,paged:usize,peak_nonpaged:usize,nonpaged:usize,pagefile:usize,peak_pagefile:usize}
        #[link(name="kernel32")]
        extern "system"{fn GetCurrentProcess()->*mut std::ffi::c_void;}
        #[link(name="psapi")]
        extern "system"{fn GetProcessMemoryInfo(process:*mut std::ffi::c_void,counters:*mut Counters,size:u32)->i32;}
        let mut c=Counters{cb:std::mem::size_of::<Counters>() as u32,faults:0,peak_working:0,working:0,peak_paged:0,paged:0,peak_nonpaged:0,nonpaged:0,pagefile:0,peak_pagefile:0};
        let size=c.cb;assert_ne!(unsafe{GetProcessMemoryInfo(GetCurrentProcess(),&mut c,size)},0);
        assert!(c.working>0&&c.peak_working>=c.working);
        println!("{marker} stage={stage} working_set_bytes={} lifetime_peak_working_set_bytes={} pagefile_bytes={} lifetime_peak_pagefile_bytes={}",c.working,c.peak_working,c.pagefile,c.peak_pagefile);
    }
    #[cfg(windows)]
    #[test]
    fn isolated_gui_reload_memory_measurement(){
        const CHILD:&str="DAS_TEST_GUI_RELOAD_MEMORY_CHILD";
        if std::env::var_os(CHILD).is_none(){
            let output=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","redesigned_workspace_smoke_tests::isolated_gui_reload_memory_measurement","--nocapture","--test-threads=1"])
                .env(CHILD,"1").output().unwrap();
            let stdout=String::from_utf8_lossy(&output.stdout);println!("{stdout}");
            eprintln!("{}",String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(),"Isolated GUI reload failed");
            assert!(stdout.contains("GUI_RELOAD_MEMORY stage=after_drop")&&stdout.contains("test result: ok. 1 passed"));
            return;
        }
        gui_memory_sample("before_fixture");
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();let path=root.join("gui-memory.json.das");
        let mut p=disc_archive::project::Project::default();
        p.capacities=vec![100_000_000];p.reserve=0;p.strategy=Strategy::Hybrid;
        let files=(0..44_000).map(|i|disc_archive::Entry{source:root.join(format!("synthetic/{i}.bin")),archive:format!("Synthetic/{i}.bin"),bytes:1024,sha256:Some("a".repeat(64))}).collect::<Vec<_>>();
        p.plan=Some(plan_mixed(&files,&p.capacities,p.reserve,p.strategy).unwrap());
        p.inventory=Some(Inventory{files,..Default::default()});
        let revision=disc_archive::project::save_new_revision(&path,&p).unwrap();
        drop(p);
        gui_memory_sample("before_open");
        let start=std::time::Instant::now();
        let opened=open_project_work(path.clone()).unwrap();
        gui_memory_sample("after_open_work");
        let mut studio=Studio::default();
        // A prior workspace may retain large derived row buffers. The
        // replacement must release them, including root grouping state.
        studio.media_unified_rows=vec![LibraryTreeRow::Root(0);44_000];
        studio.media_library_groups=vec![vec![0;44_000]];studio.media_library_collapsed.insert(0);
        studio.apply_work(opened);
        assert!(studio.media_unified_rows.is_empty()&&studio.media_unified_rows.capacity()==0);
        assert!(studio.media_library_groups.is_empty()&&studio.media_library_groups.capacity()==0&&studio.media_library_collapsed.is_empty());
        assert_eq!(studio.project_revision.as_ref(),Some(&revision));assert_eq!(studio.inventory.as_ref().unwrap().files.len(),44_000);
        assert_eq!(studio.plan.as_ref().unwrap().discs.iter().map(|d|d.files.len()).sum::<usize>(),44_000);
        gui_memory_sample("after_apply_work");
        let ctx=egui::Context::default();
        for tab in [0,1]{
            studio.tab=tab;
            for _ in 0..2{
                let input=egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,600.))),..Default::default()};
                let output=ctx.run(input,|ctx|studio.render(ctx));
                assert!(!output.shapes.is_empty());assert!(studio.worker.is_none());assert!(!studio.dirty);
            }
        }
        gui_memory_sample("after_idle_render");
        println!("GUI_RELOAD_MEASUREMENT rows=44000 elapsed_ms={}",start.elapsed().as_millis());
        drop(studio);drop(ctx);
        gui_memory_sample("after_drop");
        let (_,after)=disc_archive::project::load_revision(&path).unwrap();assert_eq!(after,revision);
    }
    #[cfg(windows)]
    #[test]
    fn isolated_gui_append_worker_memory_measurement(){
        use disc_archive::media::{ConnectionSettings,Mapping,Scope,Service};
        use disc_archive::media_api::{Review,Version,MediaFile,FileState};
        use disc_archive::media_inventory as inv;
        const CHILD:&str="DAS_TEST_GUI_APPEND_MEMORY_CHILD";
        if std::env::var_os(CHILD).is_none(){
            let output=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","redesigned_workspace_smoke_tests::isolated_gui_append_worker_memory_measurement","--nocapture","--test-threads=1"])
                .env(CHILD,"1").output().unwrap();
            let stdout=String::from_utf8_lossy(&output.stdout);println!("{stdout}");
            eprintln!("{}",String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(),"Isolated GUI append failed");
            assert!(stdout.contains("GUI_APPEND_MEMORY stage=after_drop")&&stdout.contains("test result: ok. 1 passed"));
            return;
        }
        let sample=|stage:&str|gui_process_memory_sample("GUI_APPEND_MEMORY",stage);
        sample("before_fixture");
        let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
        let old=root.join("old");let new=root.join("media");std::fs::create_dir(&old).unwrap();std::fs::create_dir(&new).unwrap();
        std::fs::write(old.join("old.bin"),b"old").unwrap();
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:new.clone()}]};
        let path=root.join("append.json.das");
        disc_archive::project::create_managed(&path,&disc_archive::project::Project::default()).unwrap();
        let (mut p,revision)=disc_archive::project::load_revision(&path).unwrap();p.sources=vec![old];p.media_connections=vec![c.clone()];
        p.inventory=Some(disc_archive::scan(&p.sources,&ScanOptions::default()).unwrap());
        let mut plan=plan_mixed(&p.inventory.as_ref().unwrap().files,&p.capacities,p.reserve,p.strategy).unwrap();
        plan.discs[0].locked=true;let original=serde_json::to_value(&plan.discs[0]).unwrap();p.plan=Some(plan);
        let revision=disc_archive::project::save_revision(&path,&revision,&p).unwrap();drop(p);
        let files=(1..=257u64).map(|id|{
            let local=new.join(format!("{id}.bin"));let bytes=id.to_le_bytes();std::fs::write(&local,bytes).unwrap();
            MediaFile{instance:c.instance.clone(),service:c.service,parent_id:1,file_id:id,remote_path:format!("/tv/{id}.bin"),bytes:8,modified:Some(std::fs::metadata(&local).unwrap().modified().unwrap()),local_path:Some(local),state:FileState::Ready}
        }).collect();
        let attempt=inv::begin(&path,&revision,&c).unwrap();
        inv::finish(&attempt,Review{version:Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files}).unwrap();
        let id=inv::load(&path,&revision,&c).unwrap().snapshot_id.unwrap();
        let selections=(1..=257u64).map(|file_id|disc_archive::media_append::Selection{settings:c.clone(),observation_id:id,file_id}).collect::<Vec<_>>();
        // Use the real review transaction, not a fabricated approval.
        for selection in &selections{inv::review_and_store(&path,&revision,&c,id,selection.file_id,None).unwrap();}
        let mut studio=Studio::default();studio.apply_work(open_project_work(path.clone()).unwrap());
        sample("before_proposal");
        let start=std::time::Instant::now();
        let proposal=disc_archive::media_append::propose_selections(&path,&revision,&selections).unwrap();
        assert_eq!(proposal.additions.len(),257);
        let expected=proposal.provenance.clone();drop(selections);
        studio.media_proposal=Some(proposal);studio.media_result_stale=false;
        let before=std::fs::read(&path).unwrap();
        let ctx=egui::Context::default();
        studio.start_confirmed_media_append(&ctx);assert!(studio.worker.is_none());assert_eq!(std::fs::read(&path).unwrap(),before);
        sample("before_confirmed_dispatch");
        studio.media_apply_confirm=true;studio.start_confirmed_media_append(&ctx);
        assert!(studio.worker.is_some()&&studio.media_proposal.is_none()&&!studio.media_apply_confirm);
        sample("after_dispatch");
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(120);
        while studio.worker.is_some(){
            studio.poll();assert!(std::time::Instant::now()<deadline,"GUI append worker did not return");
            if studio.worker.is_some(){std::thread::sleep(std::time::Duration::from_millis(10));}
        }
        assert!(!studio.status_error,"{}",studio.status);
        assert_eq!(studio.tab,1);assert!(!studio.dirty);assert_eq!(studio.media_provenance,expected);
        assert_eq!(studio.inventory.as_ref().unwrap().files.len(),258);
        assert_eq!(serde_json::to_value(&studio.plan.as_ref().unwrap().discs[0]).unwrap(),original);
        let (saved,latest)=disc_archive::project::load_revision(&path).unwrap();
        assert_ne!(latest,revision);assert_eq!(studio.project_revision.as_ref(),Some(&latest));assert_eq!(saved.media_provenance,expected);
        assert_eq!(inv::load(&path,&latest,&c).unwrap().snapshot_id,Some(id));
        drop(saved);drop(expected);drop(before);
        sample("after_worker_reload");
        for _ in 0..2{
            let input=egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1200.,600.))),..Default::default()};
            let out=ctx.run(input,|ctx|studio.render(ctx));assert!(!out.shapes.is_empty());assert!(studio.worker.is_none()&&!studio.dirty);
        }
        sample("after_idle_render");
        println!("GUI_APPEND_MEASUREMENT candidates=257 elapsed_ms={}",start.elapsed().as_millis());
        drop(studio);drop(ctx);sample("after_drop");
        let (_,after)=disc_archive::project::load_revision(&path).unwrap();assert_eq!(after,latest);
    }
    #[test]
    fn image_verification_handoff_preserves_historical_receipt_and_invalidates_pair_result(){
        let mut s=Studio::default();
        let ctx=egui::Context::default();
        let image=PathBuf::from("synthetic.iso");let manifest=PathBuf::from("synthetic.json.dam");
        let receipt=||disc_archive::image::VerificationReceipt{files:1,payload_bytes:1,image_bytes:2048,sha256:"a".repeat(64)};
        assert!(!s.start_image_verification(&ctx));assert!(s.worker.is_none());
        let historical=disc_archive::image::ImageReceipt{number:1,label:"DISC_001".into(),bytes:2048,sha256:"a".repeat(64),filesystem:"UDF 2.01".into(),output:image.clone(),verified_files:1};
        s.apply_work(Work::ImageCreated(historical,manifest.clone(),true));
        assert!(s.image_receipt_recovered&&s.image_receipt.is_some()&&s.verify_receipt.is_none());
        assert_eq!(s.verification_target(),Some((manifest.clone(),image.clone())));
        assert!(s.worker.is_none()&&s.burn_requests.is_empty()&&!s.burn_confirm);
        s.apply_work(Work::ImageVerified(receipt()));
        assert!(s.verify_receipt.is_some()&&s.image_receipt_recovered);
        s.select_verification_image(Some(image.clone()));
        assert!(s.verify_receipt.is_none());assert!(s.image_receipt.is_some());
        s.apply_work(Work::ImageVerified(receipt()));
        s.select_verification_manifest(Some(manifest.clone()));
        assert!(s.verify_receipt.is_none());
        s.close_prompt=true;assert!(!s.start_image_verification(&ctx));s.close_prompt=false;
        s.apply_work(Work::ImageVerified(receipt()));
        s.select_verification_image(None);s.select_verification_manifest(None);
        assert!(s.verify_receipt.is_none()&&s.verification_target().is_none());
        assert!(!s.start_image_verification(&ctx));
        assert_eq!(s.prepared_images,vec![image]);assert!(s.image_receipt_recovered);
        assert!(s.worker.is_none()&&s.burn_requests.is_empty()&&!s.burn_confirm);
    }
    #[test]
    fn managed_image_target_requires_exact_saved_revision_and_pending_disc(){
        let mut s=Studio::default();
        let e=disc_archive::Entry{source:PathBuf::from("synthetic.bin"),archive:"synthetic.bin".into(),bytes:1,sha256:None};
        s.plan=Some(plan_mixed(&[e],&[100_000_000],0,Strategy::Hybrid).unwrap());
        let n=s.plan.as_ref().unwrap().discs[0].number;
        assert!(s.managed_image_target(n).is_none());
        let path=PathBuf::from("synthetic.json.das");
        s.project_path=Some(path.clone());assert!(s.managed_image_target(n).is_none());
        s.project_revision=Some("exact-saved-revision".into());
        assert_eq!(s.managed_image_target(n),Some((path.clone(),"exact-saved-revision".into(),n)));
        assert!(s.managed_image_target(usize::MAX).is_none());
        s.dirty=true;assert!(s.managed_image_target(n).is_none());s.dirty=false;
        s.inventory_stale=true;assert!(s.managed_image_target(n).is_none());s.inventory_stale=false;
        s.history_error=Some("unavailable".into());assert!(s.managed_image_target(n).is_none());s.history_error=None;
        s.close_prompt=true;assert!(s.managed_image_target(n).is_none());s.close_prompt=false;
        assert!(s.managed_image_target(n).is_some());assert!(s.worker.is_none());
        assert!(s.image_receipt.is_none()&&s.verify_receipt.is_none());
        s.plan.as_mut().unwrap().discs[0].files.clear();assert!(s.managed_image_target(n).is_none());
    }
    #[test]
    fn overview_routes_combined_source_holds_to_library(){
        let mut s=Studio::default();
        s.combined_hold=Some(disc_archive::media_append::CombinedHold{revision:"fixture".into(),rows:vec![]});
        assert_eq!(s.next_workspace(),(0,"Resolve source review issues"));
        assert!(s.combined_hold.is_some()&&s.worker.is_none()&&!s.dirty);
        s.global_selection_dirty=true;
        assert_eq!(s.next_workspace(),(0,"Review pending source selections"));
        s.global_selection_dirty=false;s.combined_hold=None;
        assert_eq!(s.next_workspace(),(0,"Select and check sources"));
    }
    #[test]
    fn overview_next_workspace_is_navigation_only(){
        let mut s=Studio::default();assert_eq!(s.next_workspace().0,0);
        let entry=disc_archive::Entry{source:PathBuf::from("synthetic.bin"),archive:"synthetic.bin".into(),bytes:1,sha256:None};
        s.replace_inventory(Some(Inventory{files:vec![entry.clone()],..Default::default()}));
        assert_eq!(s.next_workspace().0,1);
        s.plan=Some(plan_mixed(&[entry],&[100_000_000],0,Strategy::Hybrid).unwrap());
        assert_eq!(s.next_workspace(),(7,"Review image preparation"));
        let d=&s.plan.as_ref().unwrap().discs[0];
        let request=batch::Request{recorder:String::new(),image:"unrelated-name.iso".into(),manifest:"unrelated-name.json.dam".into(),sha256:"a".repeat(64)};
        s.readiness=Some(Ok(batch::Readiness{discs:vec![batch::ReadyDisc{number:d.number,label:d.label.clone(),files:d.files.len(),status:"Ready - saved metadata matches".into(),request:Some(request)}],unavailable_images:0}));
        assert_eq!(s.next_workspace(),(7,"Verify prepared image contents"));
        if let Some(Ok(list))=&mut s.readiness{list.discs[0].request=None;list.discs[0].status="Attention - multiple matching images".into();}
        assert_eq!(s.next_workspace(),(7,"Review image preparation"));
        s.history_error=Some("Unavailable journal".into());assert_eq!(s.next_workspace(),(9,"Review unavailable recording history"));s.history_error=None;
        s.global_selection_dirty=true;assert_eq!(s.next_workspace(),(0,"Review pending source selections"));s.global_selection_dirty=false;
        s.inventory_stale=true;assert_eq!(s.next_workspace().0,1);s.inventory_stale=false;
        s.dirty=true;assert_eq!(s.next_workspace().0,1);s.dirty=false;
        s.plan.as_mut().unwrap().discs[0].files.clear();assert_eq!(s.next_workspace(),(9,"Review recording and verification evidence"));
        assert!(s.worker.is_none()&&s.project_revision.is_none()&&s.media_proposal.is_none()&&s.burn_requests.is_empty());
    }
    #[test]
    fn inventory_summary_caches_totals_and_invalidates_equal_length_replacement(){
        let mut s=Studio::default();
        let entry=|name:String,bytes:u64,hashed:bool|disc_archive::Entry{source:PathBuf::from(&name),archive:name,bytes,sha256:hashed.then(||"a".repeat(64))};
        let files=(0..44_000).map(|i|entry(format!("Root{}/{i}.bin",i%1000),2,true)).collect::<Vec<_>>();
        s.replace_inventory(Some(Inventory{files,..Default::default()}));
        let files=&s.inventory.as_ref().unwrap().files;
        let start=std::time::Instant::now();
        let summary=s.inventory_filter.summary(files);
        assert_eq!(summary.bytes,88_000);assert!(summary.all_hashed);
        let roots=s.inventory_filter.root_totals(files);assert_eq!(roots.len(),1000);
        assert!(roots.iter().all(|(_,n,b)|*n==44&&*b==88));
        let first=start.elapsed();
        let start=std::time::Instant::now();
        for _ in 0..1000{
            assert_eq!(s.inventory_filter.summary(files).bytes,88_000);
            assert_eq!(s.inventory_filter.root_totals(files).len(),1000);
        }
        println!("INVENTORY_SUMMARY_MEASUREMENT rows=44000 roots=1000 first_us={} cached_1000_us={}",first.as_micros(),start.elapsed().as_micros());
        let files=(0..44_000).map(|i|entry(format!("Other/{i}.bin"),3,false)).collect::<Vec<_>>();
        s.replace_inventory(Some(Inventory{files,..Default::default()}));
        assert!(s.inventory_filter.summary.is_none()&&s.inventory_filter.roots.is_none());
        let files=&s.inventory.as_ref().unwrap().files;
        let summary=s.inventory_filter.summary(files);assert_eq!(summary.bytes,132_000);assert!(!summary.all_hashed);
        assert_eq!(s.inventory_filter.root_totals(files),&[("Other".to_owned(),44_000,132_000)]);
        s.replace_inventory(None);assert!(s.inventory_filter.summary.is_none()&&s.inventory_filter.roots.is_none());
    }
    #[test]
    fn inventory_filter_caches_query_and_invalidates_same_length_replacement(){
        let mut s=Studio::default();
        let entry=|name:&str|disc_archive::Entry{source:PathBuf::from(name),archive:name.into(),bytes:1,sha256:None};
        let files=(0..20_000).map(|i|entry(&format!("Series/{i}.mkv"))).collect::<Vec<_>>();
        s.replace_inventory(Some(Inventory{files,..Default::default()}));
        let start=std::time::Instant::now();
        s.inventory_filter.refresh(&s.inventory.as_ref().unwrap().files,"SERIES/19");
        let first=start.elapsed();
        assert_eq!(s.inventory_filter.count(20_000),1111);
        let start=std::time::Instant::now();
        for _ in 0..1000{s.inventory_filter.refresh(&s.inventory.as_ref().unwrap().files,"series/19");assert_eq!(s.inventory_filter.index(0),19);}
        println!("INVENTORY_FILTER_MEASUREMENT rows=20000 first_us={} cached_1000_us={}",first.as_micros(),start.elapsed().as_micros());
        s.replace_inventory(Some(Inventory{files:(0..20_000).map(|i|entry(&format!("Other/{i}.mkv"))).collect(),..Default::default()}));
        s.inventory_filter.refresh(&s.inventory.as_ref().unwrap().files,"series/19");
        assert_eq!(s.inventory_filter.count(20_000),0);
        s.inventory_filter.refresh(&s.inventory.as_ref().unwrap().files,"");
        assert_eq!(s.inventory_filter.count(20_000),20_000);assert_eq!(s.inventory_filter.index(19_999),19_999);
    }
    #[test]
    fn initial_review_action_requires_exact_complete_saved_membership(){
        let mut s=Studio::default();
        let c=disc_archive::media::ConnectionSettings{instance:"tv".into(),service:disc_archive::media::Service::Sonarr,base_url:"https://example.invalid".into(),scope:disc_archive::media::Scope::All,mappings:vec![]};
        s.media_connections=vec![c];s.project_path=Some("fixture.json.das".into());s.project_revision=Some("rev".into());
        let row=SourceCheckRow{instance:"tv".into(),state:"Complete",counts:Some(disc_archive::media_inventory::SourceCounts{files:1,bytes:1,ready:0,blocked:1,changes:0}),detail:String::new()};
        assert!(!s.initial_review_ready());
        s.source_check=Some(("old".into(),vec![row.clone()]));assert!(!s.initial_review_ready());
        s.source_check=Some(("rev".into(),vec![row.clone()]));assert!(s.initial_review_ready());
        s.dirty=true;assert!(!s.initial_review_ready());s.dirty=false;
        s.global_selection_dirty=true;assert!(!s.initial_review_ready());s.global_selection_dirty=false;
        s.source_check.as_mut().unwrap().1[0].instance="other".into();assert!(!s.initial_review_ready());
        s.source_check.as_mut().unwrap().1[0]=row;
        s.source_check.as_mut().unwrap().1[0].state="Stale";assert!(!s.initial_review_ready());
    }
    #[test]
    fn choosing_browser_parent_consolidates_unprotected_descendants_only(){
        let mut s=Studio::default();let parent=PathBuf::from("root");let child=parent.join("child");
        s.sources=vec![child.clone()];s.refreshable_sources=vec![child.clone()];
        s.select_browser_parent(parent.clone());assert_eq!(s.sources,vec![child.clone()]);
        s.refreshable_sources.clear();s.select_browser_parent(parent.clone());
        assert_eq!(s.sources,vec![parent]);assert!(s.dirty);
    }
    #[test]
    fn media_actions_require_explicit_http_and_saved_connection(){
        use disc_archive::media::{ConnectionSettings,Service};
        let mut c=ConnectionSettings{instance:"test".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),scope:disc_archive::media::Scope::All,mappings:vec![]};
        assert!(!media_action_allowed(&c,MediaAction::Test,false,false));
        assert!(!media_action_allowed(&c,MediaAction::Review,false,false));
        assert!(!media_action_allowed(&c,MediaAction::Discover,false,false));
        assert!(media_action_allowed(&c,MediaAction::Discover,true,false));
        assert!(media_action_allowed(&c,MediaAction::Test,true,false));
        assert!(!media_action_allowed(&c,MediaAction::Delete,true,false));
        assert!(media_action_allowed(&c,MediaAction::Delete,false,true));
        c.base_url="https://example.invalid".into();
        assert!(media_action_allowed(&c,MediaAction::Review,false,false));
        let t=tempfile::tempdir().unwrap();let path=t.path().join("project.json.das");
        let mut p=disc_archive::project::Project::default();p.media_connections.push(c.clone());
        let rev=disc_archive::project::save_new_revision(&path,&p).unwrap();
        assert!(check_saved_media(&path,&rev,&c).is_ok());
        assert!(check_saved_media(&path,"stale",&c).is_err());
        c.base_url="https://other.invalid".into();
        assert!(check_saved_media(&path,&rev,&c).is_err());
        let mut s=Studio::default();
        s.run_media_action(&egui::Context::default(),c,MediaAction::Review);
        assert!(s.worker.is_none());
    }
    #[test]
    fn draft_browse_requires_exact_persisted_identity_and_trust(){
        use disc_archive::media::{ConnectionSettings,HttpTrust,RegisteredService,Scope,Service,ServiceRegistry};
        let temp=tempfile::tempdir().unwrap();let base=temp.path().canonicalize().unwrap();let path=base.join("project.json.das");
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let mut entry=RegisteredService::from_connection(&c);entry.http_trust=Some(HttpTrust::for_connection(&c));
        let mut registry=ServiceRegistry::default();registry.upsert(entry.clone(),false).unwrap();
        ServiceRegistry::save(&base,&ServiceRegistry::default(),&registry).unwrap();
        let registered=(base.clone(),entry.clone());
        assert!(check_inline_browse(None,Some(&registered),&c,true).is_ok());
        assert!(check_inline_browse(None,Some(&registered),&c,false).is_err());
        assert!(check_inline_browse(None,None,&c,true).is_err());
        let mut p=disc_archive::project::Project::default();p.media_connections.push(c.clone());
        let rev=disc_archive::project::save_new_revision(&path,&p).unwrap();
        let saved=(path.clone(),rev.clone());
        assert!(check_inline_browse(Some(&saved),Some(&registered),&c,true).is_err(),"Global trust must not override a saved untrusted endpoint");
        p.media_http_trust.push(HttpTrust::for_connection(&c));
        let rev2=disc_archive::project::save_revision(&path,&rev,&p).unwrap();
        let current=(path.clone(),rev2);
        let bytes=std::fs::read(&path).unwrap();
        let mut draft=c.clone();draft.scope=Scope::Selected{roots:vec![],parent_ids:vec![1]};
        assert!(check_inline_browse(Some(&current),None,&draft,true).is_ok());
        assert!(check_saved_media(&path,&current.1,&draft).is_err(),"Inventory access still requires exact saved scope");
        assert!(check_inline_browse(Some(&saved),Some(&registered),&draft,true).is_err());
        draft.base_url="http://other.invalid".into();
        assert!(check_inline_browse(Some(&current),Some(&registered),&draft,true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        let mut changed=registry.clone();let mut changed_entry=entry;changed_entry.http_trust=None;changed.upsert(changed_entry,true).unwrap();
        ServiceRegistry::save(&base,&registry,&changed).unwrap();
        assert!(check_inline_browse(None,Some(&registered),&c,true).is_err());
        assert!(check_inline_browse(Some(&current),Some(&registered),&c,true).is_ok(),"Project authorization stays independent of global trust");
    }
    #[test]
    fn category_selection_inherits_unloaded_roots_and_preserves_other_group(){
        let mut s=Studio::default();let root=PathBuf::from("root");let child=root.join("child");let other=PathBuf::from("other");let unc=PathBuf::from(r"\\server\share");
        s.local_browser_roots=vec![root.clone(),other.clone()];s.sources=vec![child.clone(),unc.clone()];
        s.refreshable_sources=vec![child.clone(),unc.clone()];
        assert_eq!(source_group_state(&s.sources,&s.local_browser_roots,&s.source_selection,false),(false,true,3));
        let before=s.sources.clone();assert!(s.set_source_group(false,true).is_err());assert_eq!(s.sources,before);assert!(!s.dirty);
        s.refreshable_sources.retain(|p|p!=&child);
        s.set_source_group(false,true).unwrap();
        assert!(s.sources.contains(&root)&&s.sources.contains(&other)&&s.sources.contains(&unc)&&!s.sources.contains(&child));
        assert_eq!(source_group_state(&s.sources,&s.local_browser_roots,&s.source_selection,false),(true,false,3));
        disc_archive::refresh::set_source_selection(&mut s.source_selection,&root,Path::new("unloaded"),false);
        assert_eq!(source_group_state(&s.sources,&s.local_browser_roots,&s.source_selection,false),(false,true,3));
        s.set_source_group(false,true).unwrap();assert!(s.source_selection.is_empty());
        s.set_source_group(false,false).unwrap();assert_eq!(s.sources,vec![unc.clone()]);assert_eq!(s.refreshable_sources,vec![unc]);
        assert_eq!(source_group_state(&s.sources,&s.local_browser_roots,&s.source_selection,false),(false,false,3));
        assert!(s.worker.is_none());assert!(s.can_create_managed());
        s.inventory=Some(Inventory::default());assert!(!s.can_create_managed());
    }
    #[test]
    fn distinct_provider_setup_preserves_historical_connection_and_trust(){
        use disc_archive::media::{ConnectionSettings,Scope,Service,HttpTrust,RegisteredService};
        let mut s=Studio::default();
        let old=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://old.invalid".into(),scope:Scope::Selected{roots:vec![],parent_ids:vec![7]},mappings:vec![]};
        let mut changed=old.clone();changed.base_url="http://new.invalid".into();
        let mut entry=RegisteredService::from_connection(&changed);entry.http_trust=Some(HttpTrust::for_connection(&changed));
        s.media_connections=vec![old.clone()];s.media_http_trust=vec![HttpTrust::for_connection(&old)];
        s.start_distinct_provider_draft(&entry).unwrap();
        let draft=s.global_draft.as_ref().unwrap();
        assert!(draft.instance.is_empty());assert_eq!(draft.base_url,changed.base_url);assert_eq!(draft.scope,Scope::All);
        assert!(!s.global_http);assert!(s.global_edit_id.is_none());assert!(s.worker.is_none());assert!(!s.dirty);
        assert_eq!(s.media_connections,vec![old.clone()]);assert_eq!(s.media_http_trust,vec![HttpTrust::for_connection(&old)]);
        assert!(s.settings_open);assert_eq!(s.tab,11);
    }
    #[test]
    fn media_proposal_confirmation_requires_current_revision_and_explicit_action(){
        use disc_archive::media::{ConnectionSettings,Scope,Service};
        use disc_archive::media_append::Proposal;
        let t=tempfile::tempdir().unwrap();let path=t.path().join("proposal.json.das");
        let c=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let mut p=disc_archive::project::Project::default();p.media_connections=vec![c.clone()];
        disc_archive::project::create_managed(&path,&p).unwrap();
        let (_,rev)=disc_archive::project::load_revision(&path).unwrap();
        let before=std::fs::read(&path).unwrap();
        let proposal=||Proposal{revision:rev.clone(),settings:c.clone(),observation_id:1,file_ids:vec![7],selections:vec![],evidence:vec![],additions:vec![],provenance:vec![],new_discs:vec![],unassigned:vec![],initial:true};
        let mut s=Studio::default();s.project_path=Some(path.clone());s.project_revision=Some(rev.clone());
        s.media_result_stale=false;s.media_connections=vec![c.clone()];s.media_proposal=Some(proposal());
        assert_eq!(s.media_proposal_workspace(),Some(0));assert_eq!(s.next_workspace(),(0,"Review prepared initial archive"));
        assert_eq!(Studio::media_proposal_row_count(s.media_proposal.as_ref().unwrap()),0);
        assert!(Studio::media_proposal_row(s.media_proposal.as_ref().unwrap(),0).is_none());
        let mut display=proposal();
        let entry=disc_archive::Entry{source:"synthetic.bin".into(),archive:"synthetic.bin".into(),bytes:1500,sha256:None};
        display.additions.push(disc_archive::refresh::Addition{entry:entry.clone(),modified:std::time::UNIX_EPOCH});
        display.new_discs.push(disc_archive::Disc{number:3,label:"Fixture".into(),capacity:700_000_000,estimated_used:2_000_000,locked:false,files:vec![entry.clone()]});
        display.unassigned.push(entry);
        assert_eq!(Studio::media_proposal_row_count(&display),3);
        assert_eq!(Studio::media_proposal_row(&display,0).as_deref(),Some("Addition: synthetic.bin | 1.50 KB"));
        assert_eq!(Studio::media_proposal_row(&display,1).as_deref(),Some("New disc 3: Fixture | 1 files | 2.00 MB / 700.00 MB"));
        assert_eq!(Studio::media_proposal_row(&display,2).as_deref(),Some("Unassigned: synthetic.bin | 1.50 KB"));
        assert!(Studio::media_proposal_row(&display,3).is_none());
        s.media_proposal.as_mut().unwrap().initial=false;
        assert_eq!(s.media_proposal_workspace(),Some(13));assert_eq!(s.next_workspace(),(13,"Review prepared media proposal"));
        s.media_proposal.as_mut().unwrap().initial=true;
        assert!(s.synchronize_media_confirmation());assert!(s.take_confirmed_media_proposal().is_none());
        assert_eq!(s.media_proposal_blocker(),None);
        s.media_apply_confirm=true;s.project_revision=Some("different".into());
        assert_eq!(s.media_proposal_blocker(),Some("Saved project revision changed; prepare a fresh proposal"));
        assert!(s.take_confirmed_media_proposal().is_none());assert!(!s.media_apply_confirm);assert!(s.media_proposal.is_some());
        s.project_revision=Some(rev.clone());s.media_apply_confirm=true;s.global_selection_dirty=true;
        assert_eq!(s.media_proposal_blocker(),Some("Apply or discard pending source selection drafts first"));
        assert!(!s.synchronize_media_confirmation());assert!(!s.media_apply_confirm);s.global_selection_dirty=false;
        // Exercise a cached provider scope draft separately from membership.
        s.activate_inline_tree(c.clone());s.media_hierarchy.as_mut().unwrap().set_parent(7,None,false);s.stash_inline_tree();
        s.media_proposal=Some(proposal());s.media_result_stale=false;s.media_apply_confirm=true;
        assert!(s.provider_scope_drafts_pending());assert!(s.take_confirmed_media_proposal().is_none());assert!(!s.media_apply_confirm);
        s.inline_cache.clear();assert!(!s.provider_scope_drafts_pending());assert!(s.media_proposal_ready());
        s.media_apply_confirm=true;s.dirty=true;assert_eq!(s.media_proposal_blocker(),Some("Unsaved project changes; save and review again"));assert!(s.take_confirmed_media_proposal().is_none());assert!(!s.media_apply_confirm);s.dirty=false;
        s.media_apply_confirm=true;s.close_prompt=true;assert!(s.take_confirmed_media_proposal().is_none());assert!(!s.media_apply_confirm);s.close_prompt=false;
        s.media_apply_confirm=true;s.media_result_stale=true;assert!(s.take_confirmed_media_proposal().is_none());assert!(!s.media_apply_confirm);s.media_result_stale=false;
        s.media_queue.push(disc_archive::media_append::Selection{settings:c.clone(),observation_id:1,file_id:7});
        s.media_apply_confirm=true;assert!(s.discard_media_proposal());assert!(!s.media_apply_confirm);assert!(s.media_proposal.is_none());
        assert_eq!(s.media_queue.len(),1);assert_eq!(s.media_queue[0].file_id,7);assert_eq!(s.media_connections,vec![c.clone()]);
        assert_eq!(std::fs::read(&path).unwrap(),before);assert!(s.worker.is_none());
        s.media_proposal=Some(proposal());assert!(s.take_confirmed_media_proposal().is_none());
        s.media_apply_confirm=true;let (taken_path,taken)=s.take_confirmed_media_proposal().unwrap();
        assert_eq!(taken_path,path);assert_eq!(taken.revision,rev);assert_eq!(taken.file_ids,vec![7]);assert!(!s.media_apply_confirm);assert!(s.media_proposal.is_none());
        assert_eq!(std::fs::read(&path).unwrap(),before);assert!(s.worker.is_none());
    }
    #[test]
    fn membership_draft_revert_and_apply_preserve_exact_saved_scope(){
        use disc_archive::media::{ConnectionSettings,Scope,Service,HttpTrust,RegisteredService,ServiceRegistry};
        let mut s=Studio::default();
        let old=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://old.invalid".into(),scope:Scope::Selected{roots:vec![],parent_ids:vec![7]},mappings:vec![]};
        let mut added=old.clone();added.instance="music".into();added.service=Service::Lidarr;added.base_url="https://new.invalid".into();added.scope=Scope::All;
        let mut registry=ServiceRegistry::default();registry.upsert(RegisteredService::from_connection(&added),false).unwrap();
        s.global_registry=Some(registry);
        s.media_connections=vec![old.clone()];s.media_http_trust=vec![HttpTrust::for_connection(&old)];
        s.activate_inline_tree(old.clone());s.stash_inline_tree();
        s.reset_provider_membership();
        s.global_whole.insert("tv".into());s.global_selected.insert("music".into());s.global_whole.insert("music".into());s.global_selection_dirty=true;
        assert_eq!(s.provider_membership_changes(),vec![("tv".into(),"Select entire service"),("music".into(),"Add entire service")]);
        s.revert_provider_membership("tv");
        assert!(!s.global_whole.contains("tv"));assert!(s.global_selection_dirty);
        assert_eq!(s.apply_provider_membership().unwrap(),1);
        assert_eq!(s.media_connections,vec![old.clone(),added.clone()]);
        assert_eq!(s.media_http_trust,vec![HttpTrust::for_connection(&old)]);assert_eq!(s.inline_cache["tv"].saved,old);
        assert!(s.dirty);assert!(!s.global_selection_dirty);assert!(s.worker.is_none());
        assert_eq!(s.apply_provider_membership().unwrap(),0);
        s.global_registry=None;s.global_selected.remove("music");s.global_whole.remove("music");s.global_selection_dirty=true;
        assert_eq!(s.apply_provider_membership().unwrap(),1);assert_eq!(s.media_connections,vec![old]);
    }
    #[test]
    fn membership_draft_refuses_observed_provider_removal_atomically(){
        use disc_archive::media::{ConnectionSettings,Scope,Service,ServiceRegistry};
        let t=tempfile::tempdir().unwrap();let path=t.path().join("membership.json.das");
        let old=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://old.invalid".into(),scope:Scope::All,mappings:vec![]};
        let mut p=disc_archive::project::Project::default();p.media_connections=vec![old.clone()];
        disc_archive::project::create_managed(&path,&p).unwrap();
        let (_,rev)=disc_archive::project::load_revision(&path).unwrap();
        let _attempt=disc_archive::media_inventory::begin(&path,&rev,&old).unwrap();
        let before=std::fs::read(&path).unwrap();
        let mut s=Studio::default();s.media_connections=vec![old.clone()];s.global_registry=Some(ServiceRegistry::default());s.project_path=Some(path.clone());s.project_revision=Some(rev);
        s.reset_provider_membership();s.global_selected.clear();s.global_whole.clear();s.global_selection_dirty=true;
        assert!(s.apply_provider_membership().is_err());assert_eq!(s.media_connections,vec![old.clone()]);
        assert!(!s.dirty);assert!(s.global_selection_dirty);assert_eq!(std::fs::read(&path).unwrap(),before);
        assert!(disc_archive::media_inventory::has_instance_history(&path,"tv").unwrap());
        s.revert_provider_membership("tv");assert!(!s.global_selection_dirty);assert_eq!(s.apply_provider_membership().unwrap(),0);
    }
    #[test]
    fn scope_drafts_apply_atomically_across_providers(){
        use disc_archive::media::{ConnectionSettings,HierarchyRules,Scope,Service,HttpTrust};
        let mut s=Studio::default();
        let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        s.media_connections=vec![a.clone(),b.clone()];s.media_http_trust=vec![HttpTrust::for_connection(&a)];
        s.activate_inline_tree(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);s.stash_inline_tree();
        s.activate_inline_tree(b.clone());s.media_hierarchy=Some(HierarchyRules::new(false));s.stash_inline_tree();
        assert!(s.apply_provider_scope_drafts().is_err());assert_eq!(s.media_connections,vec![a.clone(),b.clone()]);assert!(!s.dirty);assert!(s.provider_scope_drafts_pending());
        s.inline_cache.get_mut("music").unwrap().rules.as_mut().unwrap().set_parent(1,None,true);
        let expected_a=s.inline_cache["tv"].rules.as_ref().unwrap().scope();
        let expected_b=s.inline_cache["music"].rules.as_ref().unwrap().scope();
        assert_eq!(s.apply_provider_scope_drafts().unwrap(),2);
        assert_eq!(s.media_connections[0].scope,expected_a);assert_eq!(s.media_connections[1].scope,expected_b);
        assert_eq!(s.media_http_trust,vec![HttpTrust::for_connection(&a)]);
        assert_eq!(s.media_connections[0].base_url,a.base_url);assert_eq!(s.media_connections[1].base_url,b.base_url);
        assert!(!s.provider_scope_drafts_pending());assert!(s.dirty);assert!(s.worker.is_none());
        assert!(s.media_instance.is_empty()&&!s.detailed_scope_draft_pending());
        assert_eq!(s.inline_cache["tv"].saved,s.media_connections[0]);assert_eq!(s.inline_cache["music"].saved,s.media_connections[1]);
        assert_eq!(s.apply_provider_scope_drafts().unwrap(),0);
        // An externally changed connection cannot reuse an old scope draft.
        let prior=s.media_connections.clone();
        s.inline_cache.get_mut("tv").unwrap().rules.as_mut().unwrap().set_parent(2,None,false);
        s.media_connections[0].base_url="https://changed.invalid".into();s.media_http_trust.clear();
        let changed=s.media_connections.clone();
        assert!(s.apply_provider_scope_drafts().is_err());assert_eq!(s.media_connections,changed);
        assert_eq!(s.inline_cache["tv"].saved,prior[0]);
    }
    #[test]
    fn individual_scope_discard_preserves_other_drafts_and_saved_settings(){
        use disc_archive::media::{ConnectionSettings,Scope,Service,HttpTrust};
        let a=ConnectionSettings{instance:"TV".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![]};
        let mut s=Studio::default();s.media_connections=vec![a.clone(),b.clone()];
        s.media_http_trust=vec![HttpTrust::for_connection(&a)];s.reset_provider_membership();
        s.activate_inline_tree(b.clone());s.media_hierarchy.as_mut().unwrap().set_parent(2,None,false);s.stash_inline_tree();
        let other=s.inline_cache["music"].rules.as_ref().unwrap().scope();
        s.activate_inline_tree(a.clone());s.media_hierarchy.as_mut().unwrap().set_parent(1,None,false);
        s.inline_expanded.extend(["tv".to_owned(),"music".to_owned()]);s.picker_focus=Some("tv".into());
        assert!(s.provider_scope_drafts_pending());
        s.discard_cached_scope_draft("tv");
        assert!(s.library_inline_id.is_none());assert!(!s.inline_cache.contains_key("tv"));
        assert!(!s.inline_expanded.contains("tv"));assert!(s.inline_expanded.contains("music"));assert!(s.picker_focus.is_none());
        assert_eq!(s.inline_cache["music"].rules.as_ref().unwrap().scope(),other);
        assert_eq!(s.media_connections,vec![a.clone(),b.clone()]);assert_eq!(s.media_http_trust,vec![HttpTrust::for_connection(&a)]);
        assert!(s.global_selected.contains("tv")&&s.global_selected.contains("music"));assert!(!s.global_selection_dirty&&!s.dirty);
        assert!(s.provider_scope_drafts_pending());
        let (_tx,rx)=std::sync::mpsc::channel();s.worker=Some(rx);
        s.discard_cached_scope_draft("music");assert!(s.inline_cache.contains_key("music"));s.worker=None;
        s.discard_cached_scope_draft("music");assert!(!s.provider_scope_drafts_pending());
        s.activate_inline_tree(a.clone());assert!(s.media_hierarchy.as_ref().unwrap().matches_scope(&a.scope));
        assert_eq!(s.media_connections,vec![a,b]);assert!(!s.dirty);
    }
    #[test]
    fn local_picker_reuses_rows_and_invalidates_on_changes(){
        let mut s=Studio::default();let root=PathBuf::from("root");
        s.add(root.clone());let before=s.cached_local_picker(false);
        assert!(std::sync::Arc::ptr_eq(&before,&s.cached_local_picker(false)));
        let children=(0..20_000).map(|i|(root.join(format!("file{i}")),false)).collect();
        s.apply_work(Work::SourceChildren(root.clone(),children));
        let now=std::time::Instant::now();let expanded=s.cached_local_picker(false);let build=now.elapsed();
        assert_eq!(expanded.len(),20_001);assert!(!std::sync::Arc::ptr_eq(&before,&expanded));
        let now=std::time::Instant::now();
        for _ in 0..1000{assert!(std::sync::Arc::ptr_eq(&expanded,&s.cached_local_picker(false)));}
        println!("LOCAL_PICKER_MEASUREMENT rows={} build_ms={} cached_1000_us={}",expanded.len(),build.as_millis(),now.elapsed().as_micros());
        s.add(PathBuf::from("another"));assert!(!std::sync::Arc::ptr_eq(&expanded,&s.cached_local_picker(false)));
        s.local_browser_open.remove(&root);s.invalidate_local_picker();assert_eq!(s.cached_local_picker(false).len(),2);
    }
    #[test]
    fn created_project_survives_failed_combined_check(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("fresh.json.das");
        let mut s=Studio::default();s.add(t.path().join("missing-source"));let draft=s.snapshot_for_scan().unwrap();
        disc_archive::project::create_managed_from_selection(&path,&draft).unwrap();
        let opened=open_project_work(path.clone()).unwrap();
        let bytes=std::fs::read(&path).unwrap();
        s.status="Creating and checking selected sources".into();
        s.apply_work(Work::CreatedAndChecked(Box::new(opened),Box::new(Work::Error("Managed project created; source check incomplete".into()))));
        assert_eq!(s.project_path.as_ref(),Some(&path));assert!(s.history_link.is_some());assert!(!s.dirty);assert!(s.status_error);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        assert!(s.inventory.is_none());assert!(s.plan.is_none());
    }
    #[test]
    fn flattened_picker_viewport_crosses_categories_and_provider_spans(){
        let spans=vec![PickerSpan::LocalGroup(false),PickerSpan::LocalRows(std::sync::Arc::new(vec![("local".into(),true,0)])),PickerSpan::LocalGroup(true),PickerSpan::LocalRows(std::sync::Arc::new(vec![])),PickerSpan::Services,PickerSpan::Provider("tv".into()),PickerSpan::Media("tv".into(),40_001),PickerSpan::Provider("music".into()),PickerSpan::Media("music".into(),2)];
        assert_eq!(spans.iter().map(PickerSpan::len).sum::<usize>(),40_009);
        assert_eq!(picker_visible_spans(&spans,1..6),vec![(1,0..1),(2,0..1),(4,0..1),(5,0..1),(6,0..1)]);
        assert_eq!(picker_visible_spans(&spans,40_005..40_009),vec![(6,40_000..40_001),(7,0..1),(8,0..2)]);
        assert!(picker_visible_spans(&spans,40_009..40_010).is_empty());
    }
    #[test]
    fn pending_worker_cannot_be_replaced(){
        let mut studio=Studio::default();
        let (tx,rx)=mpsc::channel();
        studio.worker=Some(rx);
        studio.spawn(&egui::Context::default(),||panic!("second worker must not run"));
        tx.send(Work::Exported("original completed".into())).unwrap();
        studio.poll();
        assert_eq!(studio.status,"original completed");
        assert!(studio.worker.is_none());
    }
}

#[cfg(test)]
mod close_lifecycle_tests{
    use super::*;
    #[test]
    fn confirmed_exit_is_terminal_even_with_dirty_project_and_media_monitor(){
        let ctx=egui::Context::default();
        let mut s=Studio::default();
        s.dirty=true;s.close_prompt=true;s.follow_media=true;s.tab=1;
        s.planning_recorder=Some("fixture-recorder".into());
        let out=ctx.run(egui::RawInput::default(),|ctx|{
            assert!(s.authorize_exit(ctx));
            s.render(ctx);
        });
        assert!(s.exit_authorized&&s.dirty&&!s.close_prompt);
        assert!(s.worker.is_none());
        assert!(out.viewport_output.values().flat_map(|v|v.commands.iter()).any(|c|matches!(c,egui::ViewportCommand::Close)));
        let _=ctx.run(egui::RawInput::default(),|ctx|s.render(ctx));
        assert!(s.worker.is_none()&&!s.close_prompt);
    }
    #[test]
    fn autosave_does_not_interrupt_held_pointer_gesture(){
        let ctx=egui::Context::default();
        let mut s=Studio::default();
        s.dirty=true;
        s.project_revision=Some("fixture".into());
        s.project_path=Some("nonexistent-fixture.json.das".into());
        let input=egui::RawInput{events:vec![egui::Event::PointerButton{
            pos:egui::pos2(30.,30.),button:egui::PointerButton::Primary,pressed:true,modifiers:egui::Modifiers::NONE}],..Default::default()};
        let _=ctx.run(input,|ctx|{assert!(ctx.input(|i|i.pointer.any_down()));});
        s.autosave_due=Some(std::time::Instant::now()-std::time::Duration::from_secs(2));
        let _=ctx.run(egui::RawInput::default(),|ctx|{
            assert!(ctx.input(|i|i.pointer.any_down()));
            s.maybe_autosave(ctx);
        });
        assert!(s.worker.is_none()&&s.dirty);
        assert!(s.autosave_due.is_some_and(|due|due>std::time::Instant::now()));
    }
    #[test]
    fn autosave_respects_exit_and_failed_revision_guards(){
        let ctx=egui::Context::default();
        let mut s=Studio::default();
        s.dirty=true;s.project_revision=Some("fixture".into());
        s.project_path=Some("nonexistent-fixture.json.das".into());
        s.autosave_blocked=true;
        let _=ctx.run(egui::RawInput::default(),|ctx|s.maybe_autosave(ctx));
        assert!(s.worker.is_none()&&s.dirty);
        s.autosave_blocked=false;s.close_prompt=true;
        let _=ctx.run(egui::RawInput::default(),|ctx|s.maybe_autosave(ctx));
        assert!(s.worker.is_none()&&s.dirty);
    }
    #[test]
    fn active_worker_blocks_exit_and_prompt_blocks_new_work(){
        let ctx=egui::Context::default();
        let mut s=Studio::default();s.close_prompt=true;
        let (tx,rx)=mpsc::channel();s.worker=Some(rx);
        let _=ctx.run(egui::RawInput::default(),|ctx|assert!(!s.authorize_exit(ctx)));
        assert!(s.close_prompt&&!s.exit_authorized&&s.worker.is_some());
        tx.send(Work::Exported("finished".into())).unwrap();s.poll();
        assert!(s.worker.is_none());
        s.spawn(&ctx,||panic!("close prompt must prevent new worker"));
        assert!(s.worker.is_none());
        let _=ctx.run(egui::RawInput::default(),|ctx|assert!(s.authorize_exit(ctx)));
        assert!(s.exit_authorized&&!s.close_prompt);
    }
}

#[cfg(test)]
#[test]
fn media_scope_rows_preserve_folder_boundaries(){
    use disc_archive::media::Service;
    use disc_archive::media_api::{MediaFile,FileState};
    let f=MediaFile{instance:"fixture".into(),service:Service::Sonarr,parent_id:7,file_id:1,remote_path:r"Z:\tv\Show\Season 1\one.mkv".into(),bytes:1,local_path:None,state:FileState::Unmapped,modified:None};
    let rows=media_scope_rows(&[f]);
    assert!(rows.contains(&("Z:/tv/Show/Season 1".into(),true)));
    assert!(rows.contains(&("Z:/tv/Show/Season 1/one.mkv".into(),false)));
    assert!(!rows.iter().any(|(p,_)|p=="Z:"));
}

#[cfg(test)]
#[test]
fn expanded_tree_has_stable_depth_and_collapses_exact_subtree(){
    let rows=vec![("/tv".into(),true),("/tv/Show".into(),true),("/tv/Show/Season 1".into(),true),("/tv/Show/Season 1/a.mkv".into(),false),("/tv/Show/Season 10".into(),true),("/tv/Show/Season 10/b.mkv".into(),false)];
    assert_eq!(visible_media_rows(&rows,&Default::default()),vec![(0,0),(1,1),(2,2),(3,3),(4,2),(5,3)]);
    let collapsed=std::collections::BTreeSet::from(["/tv/Show/Season 1".into()]);
    assert_eq!(visible_media_rows(&rows,&collapsed),vec![(0,0),(1,1),(2,2),(4,2),(5,3)]);
    let mut large=vec![("/tv".into(),true)];
    for i in 0..20_000{large.push((format!("/tv/Show {i}"),true));large.push((format!("/tv/Show {i}/file.mkv"),false));}
    let start=std::time::Instant::now();let visible=visible_media_rows(&large,&Default::default());
    assert_eq!(visible.len(),40_001);
    println!("MEDIA_TREE_MEASUREMENT rows={} elapsed_ms={}",visible.len(),start.elapsed().as_millis());
}

#[cfg(test)]
#[test]
fn media_tree_ownership_conflicts_use_same_identity_as_visible_rows(){
    for (first,alias) in [("D:/TV/Show/one.mkv","d:/tv/show/ONE.MKV/"),
        ("//SERVER/Share/TV/one.mkv","//server/share/tv/ONE.MKV/"),
        ("/tv/Show/one.mkv","/tv/Show/one.mkv/")]{
        assert!(build_parent_trees(vec![(1,first.into()),(2,alias.into())]).is_err());
        let mut trees=build_parent_trees(vec![(1,first.into())]).unwrap();
        let before=trees.clone();
        let branch=build_parent_trees(vec![(2,alias.into())]).unwrap();
        assert!(merge_parent_branch(&mut trees,2,branch).is_err());
        assert_eq!(trees,before);
    }
    let mut trees=build_parent_trees(vec![(1,"/tv/Show/one.mkv".into())]).unwrap();
    let branch=build_parent_trees(vec![(2,"/tv/show/one.mkv".into())]).unwrap();
    merge_parent_branch(&mut trees,2,branch).unwrap();
    assert_eq!(trees.len(),2);
}
#[cfg(test)]
#[test]
fn media_tree_trailing_separator_aliases_remain_visible(){
    for (file,alias) in [("D:/TV/Show/one.mkv","D:/TV/Show/one.mkv/"),
        ("//SERVER/Share/TV/one.mkv","//SERVER/Share/TV/one.mkv/"),
        ("/tv/Show/one.mkv","/tv/Show/one.mkv/")]{
        let expected=media_path_rows([file]);
        for rows in [media_path_rows([alias]),media_path_rows([alias,file]),media_path_rows([file,alias])]{
            assert_eq!(rows,expected);
            let visible=visible_media_rows(&rows,&Default::default());
            assert_eq!(visible.len(),rows.len());
            assert_eq!(visible.iter().filter(|(i,_)|!rows[*i].1).count(),1);
            let directory=rows.iter().find(|(_,d)|*d).unwrap().0.clone();
            let collapsed=std::collections::BTreeSet::from([directory]);
            assert!(!visible_media_rows(&rows,&collapsed).iter().any(|(i,_)|!rows[*i].1));
        }
    }
}
#[cfg(test)]
#[test]
fn media_tree_coalesces_windows_directory_aliases_without_merging_posix_case(){
    let rows=media_path_rows(["D:/TV/Show/Season/one.mkv","d:/tv/show/season/two.mkv",
        "d:/TV/SHOW/SEASON/ONE.MKV","/tv/Show/one.mkv","/tv/show/two.mkv"]);
    let key=|p:&str|owner_expansion_key(p);
    assert_eq!(rows.iter().filter(|(p,d)|*d&&key(p)=="d:/tv/show/season").count(),1);
    assert_eq!(rows.iter().filter(|(p,d)|!*d&&key(p)=="d:/tv/show/season/one.mkv").count(),1);
    assert!(rows.iter().any(|(p,d)|*d&&p=="/tv/Show"));
    assert!(rows.iter().any(|(p,d)|*d&&p=="/tv/show"));
    let visible=visible_media_rows_by(&rows,|p|key(p)=="d:/tv/show/season");
    assert!(!visible.iter().any(|(i,_)|!rows[*i].1&&key(&rows[*i].0).starts_with("d:/tv/")));
    assert_eq!(visible.iter().filter(|(i,_)|!rows[*i].1&&rows[*i].0.starts_with("/tv/")).count(),2);
    let unc=media_path_rows(["//SERVER/Share/TV/one.mkv","//server/share/tv/two.mkv"]);
    assert_eq!(unc.iter().filter(|(_,d)|*d).count(),2);
    assert_eq!(visible_media_rows_by(&unc,|p|key(p)=="//server/share/tv").len(),2);
}
#[cfg(test)]
#[test]
fn unified_tree_expansion_survives_windows_alias_refresh_without_posix_case_coupling(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},
        roots:vec!["D:/TV".into()],parents:vec![LibraryItem{id:1,path:Some("D:/TV/Show".into()),title:"Show".into()}]};
    let groups=vec![vec![0],vec![]];
    let original=build_parent_trees(vec![(1,"D:/TV/Show/Season/one.mkv".into())]).unwrap();
    let refreshed=build_parent_trees(vec![(1,"d:/tv/show/season/one.mkv".into())]).unwrap();
    let mut collapsed=OwnerPathCollapse::default();
    toggle_owner_path(&mut collapsed,1,"D:/TV/Show/Season");
    for trees in [&original,&refreshed]{
        assert_eq!(unified_library_rows(&library,&groups,trees,&Default::default(),&Default::default(),&collapsed).len(),3);
    }
    toggle_owner_path(&mut collapsed,1,"d:/tv/show/season/");
    assert_eq!(unified_library_rows(&library,&groups,&refreshed,&Default::default(),&Default::default(),&collapsed).len(),4);
    assert!(collapsed.is_empty());
    toggle_owner_path(&mut collapsed,1,"//SERVER/Share/TV/Season");
    assert!(owner_path_collapsed(&collapsed,1,"//server/share/tv/season/"));
    assert!(!owner_path_collapsed(&collapsed,2,"//server/share/tv/season"));
    toggle_owner_path(&mut collapsed,1,"/tv/Show/Season");
    assert!(!owner_path_collapsed(&collapsed,1,"/tv/show/Season"));
    assert!(!owner_path_collapsed(&collapsed,1,"/tv/Show/Season2"));
}
#[cfg(test)]
#[test]
fn unified_tree_hidden_ancestor_collapse_cannot_hide_owner_descendants(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},roots:vec!["/tv".into()],parents:vec![LibraryItem{id:1,path:Some("/tv/show".into()),title:"Show".into()}]};
    let groups=vec![vec![0],vec![]];
    let mixed=build_parent_trees(vec![(1,"/tv/show/Season/one.mkv".into()),(1,"/tv/other/two.mkv".into())]).unwrap();
    let inside=build_parent_trees(vec![(1,"/tv/show/Season/one.mkv".into())]).unwrap();
    let mut collapsed=OwnerPathCollapse::default();
    toggle_owner_path(&mut collapsed,1,"/tv");
    assert_eq!(unified_library_rows(&library,&groups,&mixed,&Default::default(),&Default::default(),&collapsed).len(),3);
    let visible=unified_library_rows(&library,&groups,&inside,&Default::default(),&Default::default(),&collapsed);
    assert_eq!(visible.len(),4);
    toggle_owner_path(&mut collapsed,1,"/tv/show");
    assert_eq!(unified_library_rows(&library,&groups,&inside,&Default::default(),&Default::default(),&collapsed).len(),4);
    toggle_owner_path(&mut collapsed,1,"/tv/show/Season");
    assert_eq!(unified_library_rows(&library,&groups,&inside,&Default::default(),&Default::default(),&collapsed).len(),3);
}
#[cfg(test)]
#[test]
fn unified_tree_shared_directory_expansion_is_owner_specific(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},
        roots:vec!["/tv".into()],parents:vec![
            LibraryItem{id:1,path:Some("/tv/shared".into()),title:"One".into()},
            LibraryItem{id:2,path:Some("/tv/shared".into()),title:"Two".into()}]};
    let trees=build_parent_trees(vec![(1,"/tv/shared/Season/one.mkv".into()),(2,"/tv/shared/Season/two.mkv".into())]).unwrap();
    let groups=vec![vec![0,1],vec![]];
    let mut collapsed=OwnerPathCollapse::default();
    let visible=|state:&OwnerPathCollapse|{
        unified_library_rows(&library,&groups,&trees,&Default::default(),&Default::default(),state)
            .iter().filter_map(|row|match row{
                LibraryTreeRow::Path{parent,row,..} if !trees[parent][*row].1=>Some(*parent),_=>None
            }).collect::<Vec<_>>()
    };
    assert_eq!(visible(&collapsed),vec![1,2]);
    toggle_owner_path(&mut collapsed,1,"/tv/shared/Season");
    assert!(owner_path_collapsed(&collapsed,1,"/tv/shared/Season"));
    assert!(!owner_path_collapsed(&collapsed,2,"/tv/shared/Season"));
    assert_eq!(visible(&collapsed),vec![2]);
    toggle_owner_path(&mut collapsed,2,"/tv/shared/Season");
    assert!(visible(&collapsed).is_empty());
    toggle_owner_path(&mut collapsed,1,"/tv/shared/Season");
    assert_eq!(visible(&collapsed),vec![1]);
    toggle_owner_path(&mut collapsed,2,"/tv/shared/Season");
    assert_eq!(visible(&collapsed),vec![1,2]);
    assert!(collapsed.is_empty());
}
#[cfg(test)]
#[test]
fn unified_tree_preserves_parent_ownership_and_expansion(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},roots:vec!["/tv".into()],parents:vec![LibraryItem{id:1,path:Some("/tv/show".into()),title:"Show".into()},LibraryItem{id:2,path:Some("/tv/show2".into()),title:"Show2".into()}]};
    let trees=build_parent_trees(vec![(1,"/tv/show/Season 1/one.mkv".into()),(2,"/tv/show2/Season 1/two.mkv".into())]).unwrap();
    let groups=vec![vec![0,1],vec![]];
    let rows=unified_library_rows(&library,&groups,&trees,&Default::default(),&Default::default(),&Default::default());
    assert_eq!(rows.len(),7);
    assert!(build_parent_trees(vec![(1,"Z:/tv/Show/one.mkv".into()),(2,"z:/TV/show/one.mkv".into())]).is_err());
    assert!(matches!(rows[0],LibraryTreeRow::Root(0)));
    assert!(matches!(rows[1],LibraryTreeRow::Parent(0)));
    assert!(matches!(rows[2],LibraryTreeRow::Path{parent:1,depth:0,..}));
    assert!(matches!(rows[4],LibraryTreeRow::Parent(1)));
    let collapsed=std::collections::BTreeSet::from([1u64]);
    assert_eq!(unified_library_rows(&library,&groups,&trees,&Default::default(),&collapsed,&Default::default()).len(),5);
}

#[cfg(test)]
#[test]
fn library_filter_controls_require_explicit_clear_of_path_restrictions(){
    use std::collections::BTreeSet;
    let empty=BTreeSet::new();
    let includes=BTreeSet::from(["/tv/Show/Season 1".to_owned()]);
    let excludes=BTreeSet::from(["/tv/Show/Season 1/extra.mkv".to_owned()]);
    assert!(media_filter_changes_allowed(&empty,&empty,false));
    assert!(!media_filter_changes_allowed(&includes,&empty,false));
    assert!(!media_filter_changes_allowed(&includes,&excludes,false));
    assert!(!media_filter_changes_allowed(&empty,&excludes,false));
    assert!(!media_filter_changes_allowed(&empty,&empty,true));
}

#[cfg(test)]
#[test]
fn unified_library_tree_large_synthetic_hierarchy(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let count=10_000usize;
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},roots:vec!["/tv".into()],parents:(0..count).map(|i|LibraryItem{id:i as u64+1,path:Some(format!("/tv/Show {i}")),title:format!("Show {i}")}).collect()};
    let records=(0..count).flat_map(|i|[(i as u64+1,format!("/tv/Show {i}/Season 1/a.mkv")),(i as u64+1,format!("/tv/Show {i}/Season 1/b.mkv"))]).collect();
    let start=std::time::Instant::now();
    let trees=build_parent_trees(records).unwrap();
    let build_ms=start.elapsed().as_millis();
    let groups=vec![(0..count).collect(),vec![]];
    let start=std::time::Instant::now();
    let rows=unified_library_rows(&library,&groups,&trees,&Default::default(),&Default::default(),&Default::default());
    assert_eq!(rows.len(),1+count*4);
    let expand_ms=start.elapsed().as_millis();
    let collapsed=std::collections::BTreeSet::from([0usize]);
    assert_eq!(unified_library_rows(&library,&groups,&trees,&collapsed,&Default::default(),&Default::default()).len(),1);
    println!("UNIFIED_TREE_MEASUREMENT parents={} files={} rows={} build_ms={} expand_ms={}",count,count*2,rows.len(),build_ms,expand_ms);
}

#[cfg(test)]
#[test]
fn unified_tree_keeps_outside_parent_paths_visible(){
    use disc_archive::media_api::{LibraryDiscovery,LibraryItem,Version};
    let library=LibraryDiscovery{version:Version{application:"Sonarr".into(),version:"4.0.0".into(),api:"v3".into()},roots:vec!["Z:/tv".into()],parents:vec![LibraryItem{id:1,path:Some("Z:/tv/Show".into()),title:"Show".into()}]};
    let groups=vec![vec![0],vec![]];
    let trees=build_parent_trees(vec![(1,"z:/TV/show/Season 1/one.mkv".into())]).unwrap();
    let rows=unified_library_rows(&library,&groups,&trees,&Default::default(),&Default::default(),&Default::default());
    assert_eq!(rows.len(),4);
    assert!(matches!(rows[2],LibraryTreeRow::Path{parent:1,depth:0,..}));
    let trees=build_parent_trees(vec![(1,"Z:/tv/Show/Season 1/one.mkv".into()),(1,"Z:/tv/Other/two.mkv".into())]).unwrap();
    let rows=unified_library_rows(&library,&groups,&trees,&Default::default(),&Default::default(),&Default::default());
    let paths:Vec<&str>=rows.iter().filter_map(|r|match r{LibraryTreeRow::Path{parent,row,..}=>Some(trees[parent][*row].0.as_str()),_=>None}).collect();
    assert!(paths.contains(&"Z:/tv/Show/Season 1/one.mkv"));
    assert!(paths.contains(&"Z:/tv/Other/two.mkv"));
}

#[cfg(test)]
#[test]
fn intersection_filter_removal_requires_explicit_reset_and_path_identity_matches_backend(){
    assert!(!library_filter_toggle_allowed(false,true,1,1));
    assert!(!library_filter_toggle_allowed(false,true,1,20));
    assert!(library_filter_toggle_allowed(false,true,2,1));
    assert!(library_filter_toggle_allowed(false,true,1,0));
    assert!(library_filter_toggle_allowed(false,false,1,1));
    assert!(!library_filter_toggle_allowed(true,false,0,0));
    assert!(same_media_path("Z:/TV/Show/","z:\\tv\\show"));
    assert!(same_media_path("//SERVER/Share/TV","//server/share/tv/"));
    assert!(!same_media_path("/TV/Show","/tv/show"));
    assert!(!same_media_path("Z:/TV/Show","Z:/TV/Show2"));
    assert!(!same_media_path("relative","relative"));
}

#[cfg(test)]
#[test]
fn selecting_saved_media_service_is_read_only_and_replaces_stale_scope(){
    use disc_archive::media::{ConnectionSettings,Service,Scope};
    let mut studio=Studio::default();
    let first=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::Selected{roots:vec!["/tv".into()],parent_ids:vec![42]}};
    let second=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::All};
    studio.media_connections=vec![first.clone(),second.clone()];
    studio.select_saved_media(first.clone());
    assert_eq!(studio.media_scope_ids,"42");
    studio.media_selected.insert(42);studio.media_delete=true;studio.media_remove_confirm=true;
    studio.select_saved_media(second.clone());
    assert!(studio.media_scope_all&&studio.media_scope_ids.is_empty()&&studio.media_scope_roots.is_empty());
    assert_eq!(studio.media_instance,"music");
    assert!(studio.media_selected.is_empty()&&studio.media_observation_id.is_none()&&!studio.media_delete&&!studio.media_remove_confirm);
    assert!(!studio.dirty&&studio.worker.is_none());
    assert_eq!(studio.media_connections,vec![first,second]);
}

#[cfg(test)]
#[test]
fn lazy_branch_merge_is_atomic_and_preserves_loaded_siblings(){
    let mut trees=build_parent_trees(vec![(7,"/music/a/one.mp3".into())]).unwrap();
    let branch=build_parent_trees(vec![(8,"/music/b/two.mp3".into())]).unwrap();
    merge_parent_branch(&mut trees,8,branch).unwrap();
    assert!(trees.contains_key(&7)&&trees.contains_key(&8));
    let before=trees.clone();
    let conflict=build_parent_trees(vec![(9,"/music/a/one.mp3".into())]).unwrap();
    assert!(merge_parent_branch(&mut trees,9,conflict).is_err());
    assert_eq!(trees,before);
    merge_parent_branch(&mut trees,9,ParentTrees::new()).unwrap();
    assert!(trees[&9].is_empty());
    assert!(is_unc_source(std::path::Path::new(r"\\server\share")));
    assert!(!is_unc_source(std::path::Path::new(r"C:\files")));
}

#[cfg(test)]
#[test]
fn inline_provider_cache_retains_independent_drafts_and_rejects_changed_snapshot(){
    use disc_archive::media::{ConnectionSettings,Service,Scope};
    let a=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://tv.invalid".into(),mappings:vec![],scope:Scope::All};
    let b=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"https://music.invalid".into(),mappings:vec![],scope:Scope::All};
    let mut studio=Studio::default();studio.media_connections=vec![a.clone(),b.clone()];
    studio.activate_inline_tree(a.clone());
    studio.media_hierarchy.as_mut().unwrap().set_parent(7,Some("/tv"),false);
    studio.media_parent_trees.insert(7,vec![("/tv/episode.mkv".into(),false)]);
    studio.media_parent_collapsed.insert(7);
    studio.activate_inline_tree(b.clone());
    assert!(studio.media_parent_trees.is_empty());
    studio.media_hierarchy.as_mut().unwrap().set_parent(7,Some("/music"),true);
    studio.media_parent_trees.insert(7,vec![("/music/track.mp3".into(),false)]);
    studio.activate_inline_tree(a.clone());
    assert!(!studio.media_hierarchy.as_ref().unwrap().path_selected(7,"/tv/new.mkv"));
    assert_eq!(studio.media_parent_trees[&7][0].0,"/tv/episode.mkv");
    assert!(studio.media_parent_collapsed.contains(&7));
    studio.activate_inline_tree(b.clone());
    assert!(studio.media_hierarchy.as_ref().unwrap().path_selected(7,"/music/new.mp3"));
    assert_eq!(studio.media_parent_trees[&7][0].0,"/music/track.mp3");
    let mut changed=a.clone();changed.base_url="https://new.invalid".into();studio.media_connections[0]=changed.clone();
    studio.activate_inline_tree(changed);
    assert!(studio.media_parent_trees.is_empty());
    assert!(studio.media_hierarchy.as_ref().unwrap().uniform());
    assert!(!studio.dirty&&studio.worker.is_none());
}

#[cfg(test)]
#[test]
fn local_source_browser_reads_one_level_without_changing_sources(){
    let temp=tempfile::tempdir().unwrap();let root=temp.path().canonicalize().unwrap();
    let dir=root.join("folder");std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("nested.bin"),b"nested").unwrap();
    std::fs::write(root.join("file.bin"),b"file").unwrap();
    let rows=source_directory_children(&root).unwrap();
    assert_eq!(rows,vec![(dir.clone(),true),(root.join("file.bin"),false)]);
    assert_eq!(source_directory_children(&dir).unwrap(),vec![(dir.join("nested.bin"),false)]);
    assert!(source_directory_children(&root.join("file.bin")).unwrap().is_empty());
    let studio=Studio::default();assert!(studio.sources.is_empty()&&!studio.dirty);
}

#[cfg(test)]
#[test]
fn selected_source_rows_share_browse_tree_without_duplicate_paths(){
    let root=PathBuf::from("root");let child=root.join("child");let file=child.join("file.bin");
    let selected=vec![child.clone(),file.clone()];
    let browse=vec![root.clone(),child.clone()];
    let cache=std::collections::BTreeMap::from([(root.clone(),vec![(child.clone(),true)]),(child.clone(),vec![(file.clone(),false)])]);
    let open=std::collections::BTreeSet::from([root.clone(),child.clone()]);
    assert_eq!(source_browser_rows(&selected,&browse,&cache,&open,false),vec![(root.clone(),true,0),(child.clone(),true,1),(file.clone(),false,2)]);
    let closed=std::collections::BTreeSet::new();
    assert_eq!(source_browser_rows(&selected,&browse,&cache,&closed,false),vec![(root,true,0),(child.clone(),true,0),(file.clone(),true,0)]);
    let empty=std::collections::BTreeMap::new();
    assert_eq!(source_browser_rows(&selected,&[],&empty,&closed,false).len(),2);
    assert!(source_browser_rows(&selected,&browse,&cache,&open,true).is_empty());
    let unc=PathBuf::from(r"\\server\share");
    assert_eq!(source_browser_rows(&[unc.clone()],&browse,&cache,&closed,true),vec![(unc,true,0)]);
}
