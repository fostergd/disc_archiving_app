//! Shared non-secret configuration and path mapping for read-only media APIs.
//! Read-only transport and credential storage are provided by media_api.
use super::*;
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum Service{Sonarr,Radarr,Lidarr}
impl Service{pub fn label(self)->&'static str{match self{Self::Sonarr=>"Sonarr",Self::Radarr=>"Radarr",Self::Lidarr=>"Lidarr"}}}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct Mapping{pub remote_root:String,pub local_root:PathBuf}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize,Default)]
pub enum Scope{#[default] All,Selected{roots:Vec<String>,parent_ids:Vec<u64>},Paths{roots:Vec<String>,parent_ids:Vec<u64>,paths:Vec<String>},PathRules{roots:Vec<String>,parent_ids:Vec<u64>,paths:Vec<String>,excluded:Vec<String>},Hierarchy(HierarchyRules)}
/// Explicit inherited selection. Root rules match component paths, parent
/// rules match API ownership, and path rules apply only to that parent.
/// Absence of a rule inherits the nearest ancestor, including unseen files.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HierarchyRules{
    pub all:bool,
    pub roots:std::collections::BTreeMap<String,bool>,
    pub parents:std::collections::BTreeMap<u64,bool>,
    pub paths:std::collections::BTreeMap<u64,std::collections::BTreeMap<String,bool>>,
}
impl HierarchyRules{
    pub fn new(all:bool)->Self{Self{all,roots:Default::default(),parents:Default::default(),paths:Default::default()}}
    pub fn uniform(&self)->bool{self.roots.is_empty()&&self.parents.is_empty()&&self.paths.is_empty()}
    pub fn scope(&self)->Scope{if self.all&&self.uniform(){Scope::All}else{Scope::Hierarchy(self.clone())}}
    /// Compare the canonical scope without cloning large rule maps on each UI frame.
    pub fn matches_scope(&self,scope:&Scope)->bool{
        if self.all&&self.uniform(){matches!(scope,Scope::All)}
        else{matches!(scope,Scope::Hierarchy(rules) if rules==self)}
    }
    /// Only the parent-ID-only legacy form has the same API enumeration
    /// and file selection semantics. Root/path intersections are NOT converted.
    pub fn from_legacy_parent_ids(scope:&Scope)->Option<Self>{
        let Scope::Selected{roots,parent_ids}=scope else{return None;};
        if !roots.is_empty()||parent_ids.is_empty()||parent_ids.len()>20_000||parent_ids[0]==0||parent_ids.windows(2).any(|p|p[0]>=p[1]){return None;}
        let mut rules=Self::new(false);
        rules.parents.extend(parent_ids.iter().map(|&id|(id,true)));
        Some(rules)
    }
    /// Root-free path filters with explicit parent IDs can be expressed by
    /// the same nearest-path rules for every requested parent. Never convert
    /// advertised-root intersections or expand beyond the hierarchy limit.
    pub fn from_legacy_parent_paths(c:&ConnectionSettings)->Option<Self>{
        c.validate().ok()?;
        let (roots,ids,paths,excluded)=match &c.scope{
            Scope::Paths{roots,parent_ids,paths}=>(roots,parent_ids,paths,&[][..]),
            Scope::PathRules{roots,parent_ids,paths,excluded}=>(roots,parent_ids,paths,excluded.as_slice()),
            _=>return None,
        };
        if !roots.is_empty()||ids.is_empty()||ids.len().checked_mul(paths.len().checked_add(excluded.len())?)?>20_000{return None;}
        let mut rules=Self::new(false);
        let mut filters=std::collections::BTreeMap::new();
        filters.extend(paths.iter().cloned().map(|p|(p,true)));
        filters.extend(excluded.iter().cloned().map(|p|(p,false)));
        for &id in ids{rules.paths.insert(id,filters.clone());}
        rules.validate().ok()?;Some(rules)
    }
    fn nearest(rules:&std::collections::BTreeMap<String,bool>,path:&str,default:bool)->bool{
        Self::nearest_override(rules,path).unwrap_or(default)
    }
    fn nearest_override(rules:&std::collections::BTreeMap<String,bool>,path:&str)->Option<bool>{
        // Parse the lookup target once, including for large disjoint rule
        // collections. Preserve longest-component matching and the existing
        // last-key tie behavior for any duplicate normalized paths.
        let Ok((prefix,parts,fold))=remote(path) else{return None;};
        let mut best:Option<(usize,bool)>=None;
        for (p,value) in rules{
            let Ok((other,components,other_fold))=remote(p) else{continue;};
            if prefix==other&&fold==other_fold&&components.len()<=parts.len()&&
                components.iter().zip(&parts).all(|(a,b)|equal(a,b,fold)){
                let depth=components.len();
                if best.map_or(true,|(previous,_)|depth>=previous){best=Some((depth,*value));}
            }
        }
        best.map(|(_,value)|value)
    }
    pub fn root_selected(&self,path:&str)->bool{Self::nearest(&self.roots,path,self.all)}
    pub fn parent_selected(&self,id:u64,path:Option<&str>)->bool{self.parents.get(&id).copied().unwrap_or_else(||path.map(|p|self.root_selected(p)).unwrap_or(self.all))}
    /// Only skip an API parent when no possible file belonging to it can
    /// be selected, even if its advertised folder differs from actual files.
    pub fn may_select_parent(&self,id:u64)->bool{
        self.paths.get(&id).is_some_and(|rules|rules.values().any(|v|*v))||
        self.parents.get(&id).copied().unwrap_or_else(||self.all||self.roots.values().any(|v|*v))
    }
    pub fn path_selected(&self,id:u64,path:&str)->bool{
        // Explicit owner path policy has precedence over the inherited
        // root default. Avoid scanning root rules when a path rule matches.
        if let Some(rules)=self.paths.get(&id){
            if let Some(value)=Self::nearest_override(rules,path){return value;}
        }
        self.parent_selected(id,Some(path))
    }
    /// Effective mixed state of an owner, including unloaded descendants.
    pub fn parent_partial(&self,id:u64,path:Option<&str>)->bool{
        self.parent_checkbox_state(id,path).1
    }
    pub fn parent_checkbox_state(&self,id:u64,path:Option<&str>)->(bool,bool){
        let effective=self.parent_selected(id,path);
        (effective,self.parent_partial_at(id,path,effective))
    }
    fn parent_partial_at(&self,id:u64,path:Option<&str>,effective:bool)->bool{
        let differs=|p:&str|self.path_selected(id,p)!=effective;
        // Each stored path is an exact match and therefore wins over
        // its ancestors. Validated rules cannot contain equivalent aliases.
        if self.paths.get(&id).is_some_and(|rules|rules.values().any(|value|*value!=effective)){
            return true;
        }
        if self.parents.contains_key(&id){return false;}
        path.is_some_and(|folder|differs(folder)||self.roots.keys().any(|p|
            path_within(p,folder).unwrap_or(false)&&differs(p)))
    }
    pub fn path_partial(&self,id:u64,path:&str)->bool{
        self.path_checkbox_state(id,path).1
    }
    pub fn path_checkbox_state(&self,id:u64,path:&str)->(bool,bool){
        let effective=self.path_selected(id,path);
        (effective,self.path_partial_at(id,path,effective))
    }
    fn path_partial_at(&self,id:u64,path:&str,effective:bool)->bool{
        // Only effective descendant changes count as mixed. A root rule
        // can be completely masked by a more specific per-parent path rule,
        // including a rule at this very node.
        // Parse the visible folder only once. Mixed-state evaluation is
        // invoked for every visible folder in both selection interfaces.
        let Ok((prefix,mut parts,fold))=remote(path) else{return false;};
        if fold{for part in &mut parts{*part=part.to_lowercase();}}
        let strict_descendant=|p:&str|{
            let Ok((other,mut components,other_fold))=remote(p) else{return false;};
            if prefix!=other||fold!=other_fold||parts.len()>=components.len(){return false;}
            if fold{for part in &mut components{*part=part.to_lowercase();}}
            components.starts_with(&parts)
        };
        // Validated owner paths have unique normalized identity, so their
        // exact stored values win without another full owner-rule lookup.
        self.paths.get(&id).is_some_and(|rules|rules.iter().any(|(p,value)|
            *value!=effective&&strict_descendant(p)))||
        (!self.parents.contains_key(&id)&&self.roots.keys().any(|p|
            strict_descendant(p)&&self.path_selected(id,p)!=effective))
    }
    pub fn set_root(&mut self,path:&str,selected:bool,descendants:&[u64]){
        self.roots.retain(|p,_|!path_within(p,path).unwrap_or(false));
        if self.root_selected(path)!=selected{self.roots.insert(path.into(),selected);}
        // Reset listed owner-wide overrides, but keep explicit path policies
        // outside the selected root even for listed owners.
        for id in descendants{self.parents.remove(id);}
        // Owners absent from the current library listing may still have
        // saved path exceptions under this root. Clear only those proven
        // path descendants; do not guess their owner-wide policy or erase
        // exceptions outside this root.
        // Remember owners with proven overlapping path rules before pruning.
        // An unlisted owner-wide policy can otherwise mask the reset after
        // its last in-root exception has been removed.
        // Parse the reset root once and collect overlap while pruning.
        // Large libraries need not traverse and parse every owner path
        // in two separate passes.
        let target=remote(path).ok();
        let mut covered=Vec::new();
        self.paths.retain(|id,rules|{
            let mut overlaps=false;
            rules.retain(|p,_|{
                let (within,covers)=match (target.as_ref(),remote(p).ok()){
                    (Some((prefix,parts,fold)),Some((other,components,other_fold)))
                        if prefix==&other&&*fold==other_fold=>{
                        let common=parts.iter().zip(&components).all(|(a,b)|equal(a,b,*fold));
                        (common&&parts.len()<=components.len(),common&&components.len()<=parts.len())
                    }
                    _=>(false,false),
                };
                overlaps|=within||covers;
                !within
            });
            if overlaps{covered.push(*id);}
            // An unrelated malformed empty map remains a validation error.
            // Only remove maps emptied by this reset.
            !overlaps||!rules.is_empty()
        });
        // Override surviving ancestor or owner policy at this root only.
        // Preserve owner-wide selection and unrelated sibling paths.
        for id in covered{
            // Retain the proven owner/root association even when the
            // explicit owner-wide policy currently agrees with the reset.
            // Otherwise a subsequent opposite root selection cannot find
            // this unlisted owner after the last path rule was pruned.
            // A surviving strict ancestor already proves membership.
            // Do not accumulate a redundant rule for every root reset
            // that agrees with that ancestor's effective selection.
            let covering=self.paths.get(&id).is_some_and(|rules|rules.keys().any(|p|
                path_within(path,p).unwrap_or(false)&&!same_root(path,p).unwrap_or(false)));
            if (self.parents.contains_key(&id)&&!covering)||self.path_selected(id,path)!=selected{
                self.paths.entry(id).or_default().insert(path.into(),selected);
            }
        }
    }
    /// Reset a root using the same listed owner intersections as its checkbox.
    /// A covering owner is not a descendant: preserve its outside-root policy.
    pub fn set_listed_root<'a>(&mut self,path:&str,selected:bool,owners:impl IntoIterator<Item=(u64,&'a str)>){
        let mut descendants=Vec::new();
        let mut covering=Vec::new();
        for (id,folder) in owners{
            if path_within(folder,path).unwrap_or(false){descendants.push(id);}
            else if path_within(path,folder).unwrap_or(false){covering.push((id,folder));}
        }
        // Establish membership before the reset. Existing root processing
        // can then prune and resolve every overlapping owner in one pass.
        for (id,folder) in covering{
            // The advertised covering folder proves membership across
            // sibling roots. Retain its owner-wide default only when no
            // existing path policy covers it; never overwrite exceptions.
            if let Some(default)=self.parents.get(&id).copied(){
                let known=self.paths.get(&id).is_some_and(|rules|
                    rules.keys().any(|p|path_within(folder,p).unwrap_or(false)));
                if !known{
                    let rules=self.paths.entry(id).or_default();
                    rules.insert(folder.to_owned(),default);
                    // Compact only the newly proven covering subtree.
                    // Retain the closest differing ancestor, including a
                    // restoration of the default below a contrary exception.
                    let mut ordered=Vec::new();
                    // Parse the covering folder once and each candidate
                    // once, rather than reparsing both for every rule.
                    if let Ok((prefix,mut base,fold))=remote(folder){
                        if fold{for part in &mut base{*part=part.to_lowercase();}}
                        for (p,value) in rules.iter(){
                            if let Ok((other,mut parts,other_fold))=remote(p){
                                if prefix!=other||fold!=other_fold{continue;}
                                if fold{for part in &mut parts{*part=part.to_lowercase();}}
                                if parts.starts_with(&base){ordered.push((parts,p.clone(),*value));}
                            }
                        }
                    }
                    ordered.sort();
                    let mut ancestors:Vec<(Vec<String>,bool)>=Vec::new();
                    for (parts,p,value) in ordered{
                        while ancestors.last().is_some_and(|(base,_)|!parts.starts_with(base)){
                            ancestors.pop();
                        }
                        if ancestors.last().is_some_and(|(base,v)|base.len()<parts.len()&&*v==value){
                            rules.remove(&p);
                        }else{
                            ancestors.push((parts,value));
                        }
                    }
                }
            }
        }
        self.set_root(path,selected,&descendants);
    }
    /// Compare effective owner path values against the root checkbox value.
    /// Include ancestor exceptions that cover the root, even for unlisted owners.
    /// A listed owner's advertised folder may be masked by a path rule.
    /// Root checkbox state must compare the effective folder, not the
    /// underlying owner-wide default.
    pub fn root_has_listed_owner_exception(&self,id:u64,folder:&str,root:&str)->bool{
        self.root_has_listed_owner_exceptions(root,std::iter::once((id,folder)))
    }
    /// Evaluate a root's listed owners without repeatedly resolving the
    /// same root selection or parsing its path for each advertised folder.
    pub fn root_has_listed_owner_exceptions<'a>(&self,root:&str,owners:impl IntoIterator<Item=(u64,&'a str)>)->bool{
        self.root_has_listed_owner_exceptions_at(root,self.root_selected(root),owners)
    }
    fn root_has_listed_owner_exceptions_at<'a>(&self,root:&str,effective:bool,owners:impl IntoIterator<Item=(u64,&'a str)>)->bool{
        let Ok((prefix,parts,fold))=remote(root) else{return false;};
        owners.into_iter().any(|(id,folder)|{
            let Ok((other,components,other_fold))=remote(folder) else{return false;};
            // A listed owner can also cover a nested advertised root.
            // Evaluate the intersection, not the owner's out-of-root default.
            prefix==other&&fold==other_fold&&
                parts.iter().zip(&components).all(|(a,b)|equal(a,b,fold))&&
                self.path_selected(id,if parts.len()<=components.len(){folder}else{root})!=effective
        })
    }
    pub fn root_has_path_exceptions(&self,path:&str)->bool{
        self.root_has_path_exceptions_at(path,self.root_selected(path))
    }
    /// Shared root checkbox evaluation for both library tree views.
    pub fn root_checkbox_state<'a>(&self,root:&str,owners:impl IntoIterator<Item=(u64,&'a str)>)->(bool,bool){
        let effective=self.root_selected(root);
        let partial=self.root_has_path_exceptions_at(root,effective)||
            self.roots.iter().any(|(p,v)|*v!=effective&&path_within(p,root).unwrap_or(false))||
            self.root_has_listed_owner_exceptions_at(root,effective,owners);
        (effective,partial)
    }
    fn root_has_path_exceptions_at(&self,path:&str,effective:bool)->bool{
        let Ok((prefix,parts,fold))=remote(path) else{return false;};
        self.paths.values().any(|rules|{
            // Resolve both overlap directions in one pass. Exact descendant
            // values win at their own node; the deepest covering rule wins
            // at the root. Keep the existing last-key tie behavior.
            let mut covering:Option<(usize,bool)>=None;
            for (p,value) in rules{
                let Ok((other,components,other_fold))=remote(p) else{continue;};
                if prefix!=other||fold!=other_fold||
                    !parts.iter().zip(&components).all(|(a,b)|equal(a,b,fold)){continue;}
                if components.len()>=parts.len()&&*value!=effective{return true;}
                if components.len()<=parts.len()&&covering.map_or(true,|(depth,_)|components.len()>=depth){
                    covering=Some((components.len(),*value));
                }
            }
            covering.is_some_and(|(_,value)|value!=effective)
        })
    }
    pub fn set_parent(&mut self,id:u64,path:Option<&str>,selected:bool){
        // Clear old selection values, not the known owner/path associations.
        // The owner-wide override still applies to files outside those paths.
        let mut known=self.paths.remove(&id).unwrap_or_default();
        for value in known.values_mut(){*value=selected;}
        if let Some(path)=path.filter(|p|remote(p).is_ok()){
            // Equivalent Windows spellings must not create duplicate rules.
            if !known.keys().any(|p|same_root(p,path).unwrap_or(false)){
                known.insert(path.into(),selected);
            }
        }
        // All retained paths now carry the same owner policy. An ancestor
        // proves membership for every descendant, so redundant descendants
        // need not consume the bounded path-rule budget.
        let mut compact=std::collections::BTreeMap::new();
        // Parse each path once. Sorting normalized component vectors puts
        // each ancestor immediately before its contiguous descendant range.
        // This avoids pairwise path parsing for large, disjoint libraries.
        let mut paths=Vec::with_capacity(known.len());
        for (p,value) in known{
            match remote(&p){
                Ok((prefix,mut parts,fold))=>{
                    if fold{for part in &mut parts{*part=part.to_lowercase();}}
                    paths.push((prefix,parts,p,value));
                }
                // Keep invalid existing entries so validation still rejects
                // them rather than silently repairing corrupt saved state.
                Err(_)=>{compact.insert(p,value);}
            }
        }
        paths.sort();
        let mut previous:Option<(String,Vec<String>)>=None;
        for (prefix,parts,p,value) in paths{
            if previous.as_ref().is_some_and(|(base,ancestor)|
                base==&prefix&&parts.starts_with(ancestor)){continue;}
            previous=Some((prefix,parts));
            compact.insert(p,value);
        }
        if !compact.is_empty(){self.paths.insert(id,compact);}
        self.parents.insert(id,selected);
    }
    pub fn set_path(&mut self,id:u64,path:&str,selected:bool){
        // An explicit owner-specific path choice establishes membership even
        // when it matches the owner policy and no earlier exception exists.
        // Retain that association for subsequent root resets while the owner
        // is absent from the listing.
        // An existing covering rule already establishes membership. After
        // clearing descendants, avoid creating a redundant rule when the
        // covering rule has the requested effective value.
        let retained_association=self.parents.contains_key(&id)&&
            !self.paths.get(&id).is_some_and(|rules|rules.keys().any(|p|
                path_within(path,p).unwrap_or(false)&&!same_root(path,p).unwrap_or(false)));
        if let Some(rules)=self.paths.get_mut(&id){rules.retain(|p,_|!path_within(p,path).unwrap_or(false));}
        // A path selection must also override more-specific inherited root
        // policies, even if the path itself already has the requested value.
        // Otherwise selecting a mixed folder leaves unloaded descendants
        // excluded (or included) by a root rule.
        let inherited_differs=self.path_selected(id,path)!=selected||
            (!self.parents.contains_key(&id)&&self.roots.keys().any(|p|
                path_within(p,path).unwrap_or(false)&&self.path_selected(id,p)!=selected));
        if inherited_differs||retained_association{self.paths.entry(id).or_default().insert(path.into(),selected);}
        // Only this owner's rules can become empty during a path edit.
        // Avoid a full scan of the other owners for every checkbox change.
        if self.paths.get(&id).is_some_and(|rules|rules.is_empty()){self.paths.remove(&id);}
    }
    pub fn validate(&self)->Result<()>{
        if self.roots.len()>4096||self.parents.len()>20_000||self.paths.len()>20_000||self.paths.values().map(|r|r.len()).sum::<usize>()>20_000||self.parents.contains_key(&0)||self.paths.contains_key(&0){bail!("Hierarchical selection exceeds limits");}
        fn validate_paths(rules:&std::collections::BTreeMap<String,bool>)->Result<()>{
            let mut seen=HashSet::new();
            for path in rules.keys(){
                let(prefix,parts,fold)=remote(path)?;
                let key=(prefix,if fold{parts.join("/").to_lowercase()}else{parts.join("/")});
                if !seen.insert(key){bail!("Duplicate hierarchical path identity");}
            }
            Ok(())
        }
        validate_paths(&self.roots)?;
        for rules in self.paths.values(){if rules.is_empty(){bail!("Empty hierarchical path rules");}validate_paths(rules)?;}
        if !self.all&&!self.roots.values().chain(self.parents.values()).chain(self.paths.values().flat_map(|v|v.values())).any(|v|*v){bail!("Select media before saving; remove an unused provider in Library / sources instead");}
        Ok(())
    }
}
impl Scope{pub fn is_all(&self)->bool{matches!(self,Self::All)}}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct ConnectionSettings{
    pub instance:String,pub service:Service,pub base_url:String,pub mappings:Vec<Mapping>,
    #[serde(default,skip_serializing_if="Scope::is_all")]
    pub scope:Scope,
}
/// Non-secret authorization for one exact saved endpoint. Scope and mapping edits do not change it.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct HttpTrust{pub instance:String,pub service:Service,pub base_url:String}
impl HttpTrust{
    pub fn for_connection(c:&ConnectionSettings)->Self{Self{instance:c.instance.clone(),service:c.service,base_url:c.base_url.clone()}}
    pub fn matches(&self,c:&ConnectionSettings)->bool{
        c.base_url.starts_with("http://")&&self.instance==c.instance&&self.service==c.service&&self.base_url==c.base_url
    }
}
pub fn validate_http_trust(rows:&[HttpTrust],connections:&[ConnectionSettings])->Result<()>{
    let mut seen=HashSet::new();
    for row in rows{
        if !seen.insert(row.instance.to_ascii_lowercase())||!connections.iter().any(|c|row.matches(c)){bail!("HTTP authorization does not match a saved connection");}
    }
    Ok(())
}
/// A per-user profile library. Do not create directories on project open;
/// callers opt in to the library explicitly. Reject redirected/non-directory
/// components rather than traversing them for profile writes.
pub fn service_profile_library(base:&Path,create:bool)->Result<PathBuf>{
    if !base.is_absolute(){bail!("Local application data directory must be absolute");}
    let meta=std::fs::symlink_metadata(base)?;
    if redirected(&meta)||!meta.is_dir(){bail!("Local application data directory is not a regular directory");}
    let mut path=base.to_path_buf();
    for name in ["DiscArchiveStudio","ServiceProfiles"]{
        path.push(name);
        match std::fs::symlink_metadata(&path){
            Ok(meta) if meta.is_dir()&&!redirected(&meta)=>{},
            Ok(_)=>bail!("Service profile library is not a regular directory"),
            Err(e) if e.kind()==std::io::ErrorKind::NotFound&&create=>{
                match std::fs::create_dir(&path){
                    Ok(())=>{},
                    Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},
                    Err(e)=>return Err(e.into()),
                }
                let meta=std::fs::symlink_metadata(&path)?;
                if redirected(&meta)||!meta.is_dir(){bail!("Service profile library is not a regular directory");}
            },
            Err(e)=>return Err(e.into()),
        }
    }
    Ok(path)
}
/// Reusable service configuration, independent of project selection and trust.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceProfile{version:u32,pub instance:String,pub service:Service,pub base_url:String,pub mappings:Vec<Mapping>}
impl ServiceProfile{
    pub fn from_connection(c:&ConnectionSettings)->Self{Self{version:1,instance:c.instance.clone(),service:c.service,base_url:c.base_url.clone(),mappings:c.mappings.clone()}}
    pub fn connection(&self)->Result<ConnectionSettings>{
        if self.version!=1{bail!("Unsupported media service profile version");}
        let c=ConnectionSettings{instance:self.instance.clone(),service:self.service,base_url:self.base_url.clone(),mappings:self.mappings.clone(),scope:Scope::All};
        c.validate()?;Ok(c)
    }
    pub fn load(path:&Path)->Result<Self>{
        let m=std::fs::symlink_metadata(path)?;
        if redirected(&m)||!m.is_file()||m.len()>1024*1024{bail!("Invalid service profile file");}
        let file=File::open(path)?;
        let mut bytes=Vec::new();file.take(1024*1024+1).read_to_end(&mut bytes)?;
        if bytes.len()>1024*1024{bail!("Service profile exceeds size limit");}
        let profile:Self=serde_json::from_slice(&bytes)?;
        profile.connection()?;Ok(profile)
    }
    pub fn save_new(&self,path:&Path)->Result<()>{
        use std::io::Write;
        self.connection()?;
        let parent=path.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let bytes=serde_json::to_vec_pretty(self)?;
        if bytes.len()>1024*1024{bail!("Service profile exceeds size limit");}
        let mut temp=tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&bytes)?;temp.as_file().sync_all()?;
        temp.persist_noclobber(path).map_err(|e|e.error)?;Ok(())
    }
}
/// Application-wide configuration. Project connections remain immutable snapshots
/// until the owner explicitly changes the project's selection.
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredService{pub profile:ServiceProfile,pub http_trust:Option<HttpTrust>}
impl RegisteredService{
    pub fn from_connection(c:&ConnectionSettings)->Self{Self{profile:ServiceProfile::from_connection(c),http_trust:None}}
    pub fn connection(&self)->Result<ConnectionSettings>{
        let c=self.profile.connection()?;
        if self.http_trust.as_ref().is_some_and(|t|!t.matches(&c)){bail!("Registry HTTP authorization does not match endpoint");}
        Ok(c)
    }
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRegistry{version:u32,pub services:Vec<RegisteredService>}
impl Default for ServiceRegistry{fn default()->Self{Self{version:1,services:vec![]}}}
impl ServiceRegistry{
    pub fn validate(&self)->Result<()>{
        if self.version!=1||self.services.len()>256{bail!("Unsupported service registry version or size");}
        validate_connections(&self.services.iter().map(RegisteredService::connection).collect::<Result<Vec<_>>>()?)
    }
    pub fn upsert(&mut self,entry:RegisteredService,replace:bool)->Result<()>{
        let c=entry.connection()?;
        let mut next=self.clone();
        if let Some(i)=next.services.iter().position(|e|e.profile.instance.eq_ignore_ascii_case(&c.instance)){
            if next.services[i]==entry{return Ok(());}
            if !replace{bail!("Service ID already configured; edit that connection explicitly");}
            next.services[i]=entry;
        }else{next.services.push(entry);}
        next.services.sort_by_key(|e|e.profile.instance.to_ascii_lowercase());next.validate()?;*self=next;Ok(())
    }
    /// Prepare explicit migration of non-secret profiles. Exact duplicates are
    /// harmless; conflicting IDs fail the entire operation. Legacy HTTP trust
    /// is never promoted into a machine-wide authorization.
    #[cfg(windows)]
    pub fn load_legacy_user_profiles()->Result<Self>{
        let base=machine::legacy_user_data()?;
        Self::load_legacy_profiles_at(&base)
    }
    #[cfg(windows)]
    pub(crate) fn load_legacy_profiles_at(base:&Path)->Result<Self>{
        if machine::is_protected_registry_base(base)?{
            bail!("Machine storage cannot be imported as a legacy user registry");
        }
        Self::load_impl(base)
    }
    /// Bind an explicit migration review to both source and destination
    /// snapshots. Reject changed input instead of silently importing it.
    pub fn review_legacy_profiles(&self,legacy:&Self)->Result<LegacyMigrationReview>{
        let next=self.merge_legacy_profiles(legacy)?;
        Ok(LegacyMigrationReview{prior:self.clone(),legacy:legacy.clone(),next})
    }
    pub fn merge_legacy_profiles(&self,legacy:&Self)->Result<Self>{
        self.validate()?;legacy.validate()?;
        let mut next=self.clone();
        for entry in &legacy.services{
            if let Some(existing)=next.services.iter().find(|e|e.profile.instance.eq_ignore_ascii_case(&entry.profile.instance)){
                if existing.profile!=entry.profile{bail!("Legacy service conflicts with a configured machine service; resolve the ID explicitly");}
                continue;
            }
            next.upsert(RegisteredService{profile:entry.profile.clone(),http_trust:None},false)?;
        }
        Ok(next)
    }
    #[cfg(windows)]
    pub fn load_machine()->Result<Self>{
        let base=machine::base()?;Self::load_protected(&base)
    }
    #[cfg(windows)]
    pub(crate) fn load_protected(base:&Path)->Result<Self>{
        machine::verify_path(&base.join("DiscArchiveStudio"),true)?;
        let path=base.join("DiscArchiveStudio").join("services.json");
        match std::fs::symlink_metadata(&path){
            Ok(_)=>machine::verify_path(&path,false)?,
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
            Err(e)=>return Err(e.into()),
        }
        Self::load_impl(base)
    }
    #[cfg(windows)]
    pub fn save_machine(expected:&Self,next:&Self)->Result<()>{
        let base=machine::base()?;
        if Self::load_machine()?!=*expected{bail!("Machine service registry changed; reload before saving");}
        Self::save_impl(&base,expected,next,true)
    }
    pub fn load_for_review(base:&Path)->Result<Self>{
        Self::load(base)
    }
    // Local-only read; a missing legacy registry is empty. Machine aliases
    // must use the protected loader, even when their spelling differs.
    pub fn load(base:&Path)->Result<Self>{
        #[cfg(windows)]
        if machine::is_protected_registry_base(base)?{return Self::load_protected(base);}
        Self::load_impl(base)
    }
    fn load_impl(base:&Path)->Result<Self>{
        let Some(dir)=registry_dir(base,false)? else{return Ok(Self::default());};
        let path=dir.join("services.json");
        match std::fs::symlink_metadata(&path){
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(Self::default()),
            Ok(m) if m.is_file()&&!redirected(&m)&&m.len()<=1024*1024=>{},
            Err(e)=>return Err(e.into()),_=>bail!("Invalid service registry file"),
        }
        let mut bytes=Vec::new();File::open(path)?.take(1024*1024+1).read_to_end(&mut bytes)?;
        if bytes.len()>1024*1024{bail!("Service registry exceeds size limit");}
        let value:Self=serde_json::from_slice(&bytes)?;value.validate()?;Ok(value)
    }
    pub fn save(base:&Path,expected:&Self,next:&Self)->Result<()>{Self::save_impl(base,expected,next,false)}
    pub(crate) fn save_impl(base:&Path,expected:&Self,next:&Self,machine_protected:bool)->Result<()>{
        use std::io::Write;
        next.validate()?;
        let bytes=serde_json::to_vec_pretty(next)?;
        if bytes.len()>1024*1024{bail!("Service registry exceeds size limit");}
        #[cfg(windows)]
        {
            if !machine_protected&&machine::is_protected_registry_base(base)?{
                bail!("Machine service registry requires the protected save operation");
            }
            if machine_protected{machine::require_administrator()?;machine::verify_path(&base.join("DiscArchiveStudio"),true)?;}
        }
        let dir=registry_dir(base,!machine_protected)?.context("Service registry directory missing")?;
        let _guard=RegistryMutationLock::acquire(&dir,machine_protected)?;
        #[cfg(windows)]
        if machine_protected&&Self::load_protected(base)?!=*expected{bail!("Machine service registry changed; reload before saving");}
        if Self::load_impl(base)?!=*expected{bail!("Service registry changed; reload before saving");}
        let path=dir.join("services.json");
        let mut temp=tempfile::NamedTempFile::new_in(&dir)?;
        #[cfg(windows)]
        if machine_protected{machine::protect_new_file(temp.path())?;}
        #[cfg(not(windows))]
        let _=machine_protected;
        temp.write_all(&bytes)?;temp.as_file().sync_all()?;
        temp.persist(&path).map_err(|e|e.error)?;
        #[cfg(windows)]
        if machine_protected{machine::verify_path(&path,false)?;}
        Ok(())
    }
}
pub struct LegacyMigrationReview{
    prior:ServiceRegistry,
    legacy:ServiceRegistry,
    next:ServiceRegistry,
}
impl LegacyMigrationReview{
    pub fn added(&self)->impl Iterator<Item=&RegisteredService>{
        self.next.services.iter().filter(|e|!self.prior.services.iter().any(|p|p.profile.instance.eq_ignore_ascii_case(&e.profile.instance)))
    }
    /// Render every reviewed mapping without truncation. Debug formatting
    /// escapes control characters so a path cannot impersonate another row.
    pub fn review_lines(&self)->Vec<String>{
        self.added().map(|e|{
            let mut row=format!("{} | {:?} | {:?}",e.profile.service.label(),e.profile.instance,e.profile.base_url);
            if e.profile.mappings.is_empty(){row.push_str("\n  No path mappings");}
            for mapping in &e.profile.mappings{
                row.push_str(&format!("\n  {:?} -> {:?}",mapping.remote_root,mapping.local_root));
            }
            row
        }).collect()
    }
    #[cfg(windows)]
    pub fn commit_machine(self)->Result<ServiceRegistry>{
        let source=machine::legacy_user_data()?;
        let destination=machine::base()?;
        self.commit_at(&source,&destination)
    }
    #[cfg(windows)]
    fn commit_at(self,source:&Path,destination:&Path)->Result<ServiceRegistry>{
        // Prevent source file writes/replacement until destination save
        // finishes. The source is never written or elevated into trust.
        use std::os::windows::fs::OpenOptionsExt;
        if machine::is_protected_registry_base(source)?{bail!("Invalid legacy source");}
        // Pin the entire source directory chain from its filesystem root
        // downwards before any file is opened. Do not canonicalize away
        // reparse points: each component must be an actual directory.
        let dir=source.join("DiscArchiveStudio");
        let _directory_guards=legacy_directory_chain(&dir)?;
        // Recheck the source classification after acquiring the guards.
        if machine::is_protected_registry_base(source)?{bail!("Invalid legacy source");}
        let mut source_guard=std::fs::OpenOptions::new().read(true).share_mode(1).custom_flags(0x00200000).open(dir.join("services.json"))
            .context("Legacy registry changed or is busy; review again")?;
        let meta=source_guard.metadata()?;
        if !meta.is_file()||redirected(&meta)||meta.len()>1024*1024{bail!("Invalid legacy registry file");}
        // Parse the exact pinned handle rather than reopening a pathname.
        let mut bytes=Vec::new();(&mut source_guard).take(1024*1024+1).read_to_end(&mut bytes)?;
        if bytes.len()>1024*1024{bail!("Legacy registry exceeds size limit");}
        let legacy:ServiceRegistry=serde_json::from_slice(&bytes)?;
        legacy.validate()?;
        let prior=ServiceRegistry::load_protected(destination)?;
        let next=self.confirm(&prior,&legacy)?;
        if next!=prior{ServiceRegistry::save_impl(destination,&prior,&next,true)?;}
        Ok(next)
    }
    pub fn confirm(self,current:&ServiceRegistry,legacy:&ServiceRegistry)->Result<ServiceRegistry>{
        if current!=&self.prior||legacy!=&self.legacy{
            bail!("Legacy migration source or destination changed; review again");
        }
        Ok(self.next)
    }
}
#[cfg(windows)]
fn legacy_directory_chain(path:&Path)->Result<Vec<File>>{
    use std::path::Component;
    if !path.is_absolute(){bail!("Legacy directory must be absolute");}
    let mut current=PathBuf::new();
    let mut guards=Vec::new();
    for component in path.components(){
        match component{
            Component::Prefix(_) => current.push(component.as_os_str()),
            Component::RootDir | Component::Normal(_) => {
                current.push(component.as_os_str());
                guards.push(legacy_directory_guard(&current)?);
            }
            _=>bail!("Invalid legacy directory component"),
        }
    }
    if guards.is_empty(){bail!("Missing legacy directory components");}
    Ok(guards)
}
#[cfg(windows)]
fn legacy_directory_guard(path:&Path)->Result<File>{
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
    // Metadata-only access does not reliably participate in Windows share
    // checks. Request actual directory read access so rename/delete denial
    // applies to the opened directory itself as well as its ancestors.
    // Fail closed if an ancestor does not permit this access.
    let file=std::fs::OpenOptions::new().read(true).share_mode(1).custom_flags(0x02200000).open(path)?;
    let meta=file.metadata()?;
    if !meta.is_dir()||redirected(&meta){bail!("Invalid legacy registry directory");}
    Ok(file)
}
struct RegistryMutationLock(Option<PathBuf>,Option<File>);
impl RegistryMutationLock{
    fn acquire(dir:&Path,machine_protected:bool)->Result<Self>{
        #[cfg(windows)]
        if machine_protected{
            // Same sentinel name as previous versions: old and new writers
            // cannot overlap. Only the creator's OS handle removes this file.
            return Ok(Self(None,Some(machine::open_mutation_lock(dir)?)));
        }
        #[cfg(not(windows))]
        let _=machine_protected;
        let lock=dir.join("services.lock");
        let file=std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).context("Service configuration is locked; inspect before retrying")?;
        Ok(Self(Some(lock),Some(file)))
    }
}
impl Drop for RegistryMutationLock{
    fn drop(&mut self){drop(self.1.take());if let Some(path)=&self.0{let _=std::fs::remove_file(path);}}
}
#[cfg(windows)]
pub(crate) fn with_machine_service_mutation_at<T>(base:&Path,entry:&RegisteredService,action:impl FnOnce()->Result<T>)->Result<T>{
    with_machine_registry_lock_at(base,|registry|{
        if !registry.services.contains(entry){bail!("Application connection changed; reload before changing its credential");}
        action()
    })
}
#[cfg(windows)]
pub(crate) fn with_machine_registry_lock_at<T>(base:&Path,action:impl FnOnce(&ServiceRegistry)->Result<T>)->Result<T>{
    machine::require_administrator()?;
    let dir=base.join("DiscArchiveStudio");
    machine::verify_path(&dir,true)?;
    let _guard=RegistryMutationLock::acquire(&dir,true)?;
    let registry=ServiceRegistry::load_protected(base)?;
    action(&registry)
}
#[cfg(windows)]
pub(crate) fn with_machine_service_mutation<T>(entry:&RegisteredService,action:impl FnOnce()->Result<T>)->Result<T>{
    with_machine_service_mutation_at(&machine::base()?,entry,action)
}
#[test]
fn legacy_migration_review_rejects_changed_source_or_destination(){
    let prior=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut legacy=prior.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let review=prior.review_legacy_profiles(&legacy).unwrap();
    assert_eq!(review.added().count(),1);
    let mut changed=legacy.clone();changed.services[0].profile.base_url="https://localhost:8990".into();
    assert!(review.confirm(&prior,&changed).is_err());
    assert!(prior.review_legacy_profiles(&legacy).unwrap().confirm(&legacy,&legacy).is_err());
    assert_eq!(prior.review_legacy_profiles(&legacy).unwrap().confirm(&prior,&legacy).unwrap(),legacy);
}
#[cfg(all(test,windows))]
#[test]
fn legacy_directory_chain_denies_ancestor_substitution(){
    let root=tempfile::tempdir().unwrap();
    let ancestor=root.path().join("ancestor");
    let source=ancestor.join("legacy");
    let dir=source.join("DiscArchiveStudio");
    std::fs::create_dir_all(&dir).unwrap();
    let guards=legacy_directory_chain(&dir).unwrap();
    assert!(guards.len()>=3);
    assert!(std::fs::rename(&ancestor,root.path().join("moved")).is_err());
    assert!(std::fs::rename(&source,ancestor.join("replacement")).is_err());
    assert!(std::fs::rename(&dir,source.join("replacement")).is_err());
    assert!(legacy_directory_chain(&dir.join("..").join("DiscArchiveStudio")).is_err());
    drop(guards);
    std::fs::rename(&ancestor,root.path().join("moved")).unwrap();
}
#[cfg(all(test,windows))]
#[test]
fn legacy_directory_guard_denies_directory_substitution(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path().join("legacy");std::fs::create_dir(&base).unwrap();
    let dir=base.join("DiscArchiveStudio");std::fs::create_dir(&dir).unwrap();
    let base_guard=legacy_directory_guard(&base).unwrap();
    let dir_guard=legacy_directory_guard(&dir).unwrap();
    assert!(std::fs::rename(&dir,base.join("replacement")).is_err());
    assert!(std::fs::rename(&base,root.path().join("moved")).is_err());
    assert!(legacy_directory_guard(&dir.join("missing")).is_err());
    drop(dir_guard);drop(base_guard);
    std::fs::rename(&dir,base.join("replacement")).unwrap();
    std::fs::rename(&base,root.path().join("moved")).unwrap();
}
#[cfg(all(test,windows))]
#[test]
fn reviewed_legacy_migration_preserves_exact_mapping_and_rejects_stale_source(){
    let root=tempfile::tempdir().unwrap();
    let source=root.path().join("source");std::fs::create_dir(&source).unwrap();
    let destination=root.path().join("destination");std::fs::create_dir(&destination).unwrap();
    machine::provision_at(&destination).unwrap();
    let empty=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![Mapping{remote_root:"/tv".into(),local_root:PathBuf::from(r"C:\fixture\tv")}],scope:Scope::All};
    let mut legacy=empty.clone();legacy.upsert(RegisteredService::from_connection(&c),false).unwrap();
    ServiceRegistry::save(&source,&empty,&legacy).unwrap();
    let path=source.join("DiscArchiveStudio").join("services.json");
    let review=empty.review_legacy_profiles(&legacy).unwrap();
    let lines=review.review_lines().join("\n");
    assert!(lines.contains("/tv")&&lines.contains("fixture")&&lines.contains("->"));
    let mut changed=legacy.clone();changed.services[0].profile.mappings[0].remote_root="/changed".into();
    ServiceRegistry::save(&source,&legacy,&changed).unwrap();
    assert!(review.commit_at(&source,&destination).is_err());
    assert_eq!(ServiceRegistry::load_protected(&destination).unwrap(),empty);
    let before=std::fs::read(&path).unwrap();
    let next=empty.review_legacy_profiles(&changed).unwrap().commit_at(&source,&destination).unwrap();
    assert_eq!(next,changed);
    assert_eq!(ServiceRegistry::load_protected(&destination).unwrap(),next);
    assert_eq!(std::fs::read(&path).unwrap(),before);
}
#[cfg(all(test,windows))]
#[test]
fn legacy_profile_import_rejects_machine_source_and_preserves_source_bytes(){
    let root=tempfile::tempdir().unwrap();
    let legacy=root.path().join("legacy");std::fs::create_dir(&legacy).unwrap();
    let protected=root.path().join("protected");std::fs::create_dir(&protected).unwrap();
    machine::provision_at(&protected).unwrap();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"http://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut entry=RegisteredService::from_connection(&c);
    entry.http_trust=Some(HttpTrust::for_connection(&c));
    let mut old=ServiceRegistry::default();old.upsert(entry,false).unwrap();
    ServiceRegistry::save(&legacy,&ServiceRegistry::default(),&old).unwrap();
    let path=legacy.join("DiscArchiveStudio").join("services.json");
    let bytes=std::fs::read(&path).unwrap();
    let imported=ServiceRegistry::load_legacy_profiles_at(&legacy).unwrap();
    let next=ServiceRegistry::default().merge_legacy_profiles(&imported).unwrap();
    assert_eq!(next.services.len(),1);
    assert!(next.services[0].http_trust.is_none());
    assert_eq!(next.services[0].profile,old.services[0].profile);
    assert_eq!(std::fs::read(&path).unwrap(),bytes);
    assert!(ServiceRegistry::load_legacy_profiles_at(&protected).is_err());
    assert!(ServiceRegistry::load_legacy_profiles_at(&machine::program_data().unwrap()).is_err());
    assert!(machine::legacy_user_data().unwrap().is_absolute());
}
#[cfg(all(test,windows))]
#[test]
fn reviewed_registry_guard_blocks_replacement_without_elevation(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path();machine::provision_at(base).unwrap();
    let empty=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let entry=RegisteredService::from_connection(&c);
    let mut registry=empty.clone();registry.upsert(entry.clone(),false).unwrap();
    ServiceRegistry::save_impl(base,&empty,&registry,true).unwrap();
    let path=base.join("DiscArchiveStudio").join("services.json");
    let before=std::fs::read(&path).unwrap();
    with_reviewed_registry(base,&entry,||{
        // A separate elevated writer must fail while the review handle lives.
        let b=base.to_path_buf();let expected=registry.clone();
        assert!(std::thread::spawn(move||ServiceRegistry::save_impl(&b,&expected,&ServiceRegistry::default(),true).is_err()).join().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(),before);
        Ok(())
    }).unwrap();
    machine::with_standard_token(||{
        with_reviewed_registry(base,&entry,||{
            assert!(machine::require_administrator().is_err());Ok(())
        }).unwrap();
    });
    ServiceRegistry::save_impl(base,&registry,&empty,true).unwrap();
    assert!(with_reviewed_registry(base,&entry,||Ok(())).is_err());
}
#[cfg(all(test,windows))]
#[test]
fn generic_registry_save_cannot_bypass_protected_storage(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path();
    machine::provision_at(base).unwrap();
    let empty=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut registry=empty.clone();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    ServiceRegistry::save_impl(base,&empty,&registry,true).unwrap();
    let path=base.join("DiscArchiveStudio").join("services.json");
    let bytes=std::fs::read(&path).unwrap();
    assert!(ServiceRegistry::save(base,&registry,&empty).is_err());
    assert!(ServiceRegistry::save(&base.join("."),&registry,&empty).is_err());
    assert_eq!(ServiceRegistry::load_for_review(base).unwrap(),registry);
    assert_eq!(std::fs::read(&path).unwrap(),bytes);
    machine::verify_path(&path,false).unwrap();
    // Test only the classifier against actual ProgramData, never mutate it.
    let known=machine::program_data().unwrap();
    assert!(machine::is_protected_registry_base(&known).unwrap());
    assert!(machine::is_protected_registry_base(&known.join(".")).unwrap());
    ServiceRegistry::save_impl(base,&registry,&empty,true).unwrap();
}
#[cfg(all(test,windows))]
#[test]
fn machine_registry_and_credential_mutations_share_lock_and_reject_stale_entries(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path();
    machine::provision_at(base).unwrap();
    let empty=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let entry=RegisteredService::from_connection(&c);
    let mut registry=empty.clone();registry.upsert(entry.clone(),false).unwrap();
    ServiceRegistry::save_impl(base,&empty,&registry,true).unwrap();
    with_machine_service_mutation_at(base,&entry,||{
        assert!(ServiceRegistry::save_impl(base,&registry,&empty,true).is_err());
        assert!(with_machine_service_mutation_at(base,&entry,||Ok(())).is_err());
        Ok(())
    }).unwrap();
    assert_eq!(ServiceRegistry::load_protected(base).unwrap(),registry);
    ServiceRegistry::save_impl(base,&registry,&empty,true).unwrap();
    let mut called=false;
    assert!(with_machine_service_mutation_at(base,&entry,||{called=true;Ok(())}).is_err());
    assert!(!called);
    assert!(!base.join("DiscArchiveStudio").join("services.lock").exists());
}
#[cfg(all(test,windows))]
#[test]
fn machine_mutation_lock_recovers_on_handle_close_without_wrapper_cleanup(){
    let root=tempfile::tempdir().unwrap();
    machine::provision_at(root.path()).unwrap();
    let dir=root.path().join("DiscArchiveStudio");
    let lock=dir.join("services.lock");
    let mut guard=RegistryMutationLock::acquire(&dir,true).unwrap();
    assert!(RegistryMutationLock::acquire(&dir,true).is_err());
    // A separate thread must also fail while the original handle is held.
    let other=dir.clone();
    assert!(std::thread::spawn(move||RegistryMutationLock::acquire(&other,true).is_err()).join().unwrap());
    // Windows closes the handle on process termination; bypass Rust Drop.
    drop(guard.1.take());
    std::mem::forget(guard);
    assert!(!lock.exists());
    drop(RegistryMutationLock::acquire(&dir,true).unwrap());
    assert!(!lock.exists());
    // Older-version sentinel cannot be safely classified as abandoned.
    std::fs::write(&lock,b"legacy").unwrap();
    assert!(RegistryMutationLock::acquire(&dir,true).is_err());
    assert_eq!(std::fs::read(&lock).unwrap(),b"legacy");
    std::fs::remove_file(&lock).unwrap();
    drop(RegistryMutationLock::acquire(&dir,true).unwrap());
}
#[cfg(all(test,windows))]
#[test]
fn machine_mutation_lock_recovers_after_forced_child_process_termination(){
    use std::{process::{Command,Stdio,Child},time::{Duration,Instant}};
    // Re-execute only this test in a disposable child. The child never
    // touches ProgramData and holds the real native lock until terminated.
    const CHILD_DIR:&str="DISC_ARCHIVE_TEST_LOCK_CHILD_DIR";
    if let Some(dir)=std::env::var_os(CHILD_DIR){
        let dir=PathBuf::from(dir);
        let _guard=RegistryMutationLock::acquire(&dir,true).unwrap();
        std::fs::write(dir.join("child-ready"),b"ready").unwrap();
        // Bound the lifetime even if the parent itself is interrupted.
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    struct ChildGuard(Child);
    impl Drop for ChildGuard{
        fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}
    }
    let root=tempfile::tempdir().unwrap();
    machine::provision_at(root.path()).unwrap();
    let dir=root.path().join("DiscArchiveStudio");
    let empty=ServiceRegistry::default();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let entry=RegisteredService::from_connection(&c);
    let mut registry=empty.clone();registry.upsert(entry.clone(),false).unwrap();
    ServiceRegistry::save_impl(root.path(),&empty,&registry,true).unwrap();
    let mut child=ChildGuard(Command::new(std::env::current_exe().unwrap())
        .args(["--exact","media::machine_mutation_lock_recovers_after_forced_child_process_termination","--nocapture"])
        .env(CHILD_DIR,&dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline=Instant::now()+Duration::from_secs(20);
    while !dir.join("child-ready").is_file(){
        assert!(child.0.try_wait().unwrap().is_none(),"lock child exited before readiness");
        assert!(Instant::now()<deadline,"lock child readiness timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(child.0.try_wait().unwrap().is_none());
    assert!(RegistryMutationLock::acquire(&dir,true).is_err());
    assert!(ServiceRegistry::save_impl(root.path(),&registry,&empty,true).is_err());
    let mut called=false;
    assert!(with_machine_service_mutation_at(root.path(),&entry,||{called=true;Ok(())}).is_err());
    assert!(!called);
    assert_eq!(ServiceRegistry::load_protected(root.path()).unwrap(),registry);
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    assert!(!dir.join("services.lock").exists(),"terminated child left a persistent lock");
    with_machine_service_mutation_at(root.path(),&entry,||Ok(())).unwrap();
    ServiceRegistry::save_impl(root.path(),&registry,&empty,true).unwrap();
    assert_eq!(ServiceRegistry::load_protected(root.path()).unwrap(),empty);
    assert!(!dir.join("services.lock").exists());
}
#[cfg(windows)]
#[path="machine_media.rs"]
pub mod machine;
fn registry_dir(base:&Path,create:bool)->Result<Option<PathBuf>>{
    if !base.is_absolute(){bail!("Local application data directory must be absolute");}
    let meta=std::fs::symlink_metadata(base)?;
    if redirected(&meta)||!meta.is_dir(){bail!("Invalid local application data directory");}
    let dir=base.join("DiscArchiveStudio");
    match std::fs::symlink_metadata(&dir){
        Ok(m) if m.is_dir()&&!redirected(&m)=>{},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
            if !create{return Ok(None);}
            match std::fs::create_dir(&dir){Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.into())}
            let m=std::fs::symlink_metadata(&dir)?;if redirected(&m)||!m.is_dir(){bail!("Invalid registry directory");}
        },
        Err(e)=>return Err(e.into()),_=>bail!("Invalid registry directory"),
    }
    Ok(Some(dir))
}
/// A mapping repair must retain the exact endpoint identity and the
/// original project scope. Global HTTP authorization is not inherited.
pub fn mapping_update(saved:&ConnectionSettings,entry:&RegisteredService)->Result<ConnectionSettings>{
    let global=entry.connection()?;
    if saved.instance!=global.instance||saved.service!=global.service||saved.base_url!=global.base_url{
        bail!("Global service endpoint or identity differs; use an explicit connection review instead");
    }
    let mut next=saved.clone();next.mappings=global.mappings;next.validate()?;Ok(next)
}
/// Adopt the exact mapping snapshot reviewed by the owner. Only the current
/// project connection changes; old observations and accepted archive entries
/// remain bound to their original settings. Never perform a network check.
// Hold a read-only Windows file handle that denies writes and replacement
// for the entire project transaction. Ordinary project users need not be
// administrators; the registry writer's atomic replacement fails while
// this handle is open. Non-Windows legacy fixtures use the existing lock.
fn with_reviewed_registry<T>(base:&Path,reviewed:&RegisteredService,action:impl FnOnce()->Result<T>)->Result<T>{
    let dir=registry_dir(base,false)?.context("Service registry directory missing")?;
    #[cfg(windows)]
    let _guard={
        use std::os::windows::fs::OpenOptionsExt;
        let path=dir.join("services.json");
        if machine::is_protected_registry_base(base)?{machine::verify_path(&path,false)?;}
        std::fs::OpenOptions::new().read(true).share_mode(1).open(&path)
            .context("Cannot hold reviewed registry; reload before applying changes")?
    };
    #[cfg(not(windows))]
    let _guard=RegistryMutationLock::acquire(&dir,false)?;
    if !ServiceRegistry::load_for_review(base)?.services.contains(reviewed){
        bail!("Application connection changed; reload and review again");
    }
    action()
}
pub fn adopt_project_mappings(project:&Path,revision:&str,registry_base:&Path,saved:&ConnectionSettings,reviewed:&RegisteredService)->Result<String>{
    with_reviewed_registry(registry_base,reviewed,||{
    let (mut p,actual)=crate::project::load_revision(project)?;
    if actual!=revision{bail!("Project changed; reopen before mapping repair");}
    let next=mapping_update(saved,reviewed)?;
    let slot=p.media_connections.iter_mut().find(|c|**c==*saved).context("Saved project connection changed")?;
    if *slot==next{bail!("Project mappings already match the reviewed global connection");}
    *slot=next;
    p.validate()?;
    if !ServiceRegistry::load_for_review(registry_base)?.services.contains(reviewed){bail!("Global connection changed during mapping review");}
    crate::project::save_revision(project,revision,&p)
    })
}
/// Endpoint replacement is deliberately not a mapping repair. API parent
/// IDs can denote different files on another server. Only unused managed
/// projects may replace an endpoint, with explicit whole-service selection
/// and exact reviewed authorization; historical providers retain their ID.
pub fn endpoint_replacement(saved:&ConnectionSettings,entry:&RegisteredService)->Result<ConnectionSettings>{
    let next=entry.connection()?;
    if saved.instance!=next.instance||saved.service!=next.service||saved.base_url==next.base_url{
        bail!("Endpoint replacement requires the same exact instance and service and a different URL; use a distinct provider ID for identity changes");
    }
    if next.base_url.starts_with("http://")&&!entry.http_trust.as_ref().is_some_and(|t|t.matches(&next)){
        bail!("Authorize the exact new HTTP endpoint in application settings first");
    }
    Ok(next)
}
pub fn adopt_unused_endpoint(project:&Path,revision:&str,registry_base:&Path,saved:&ConnectionSettings,reviewed:&RegisteredService)->Result<String>{
    with_reviewed_registry(registry_base,reviewed,||{
    let next=endpoint_replacement(saved,reviewed)?;
    let (p,actual)=crate::project::load_revision(project)?;
    if actual!=revision||!p.media_connections.contains(saved){bail!("Saved project connection changed; reopen before replacement");}
    fn check_unused(p:&crate::project::Project)->Result<()>{
        let history=crate::refresh::bound_history(p)?;
        if p.plan.is_some()||!p.media_appended.is_empty()||!p.media_provenance.is_empty()||!p.media_relocations.is_empty()||!p.manual_archive.is_empty()||!p.prepared_images.is_empty()||!history.records.is_empty(){
            bail!("Project has archive evidence or a plan; retain the historical connection and configure a distinct provider ID");
        }
        Ok(())
    }
    check_unused(&p)?;
    if !ServiceRegistry::load_for_review(registry_base)?.services.contains(reviewed){bail!("Application connection changed; reload and review again");}
    crate::media_inventory::without_instance_history(project,&saved.instance,||{
        let (mut p,actual)=crate::project::load_revision(project)?;
        if actual!=revision{bail!("Project changed; reopen before endpoint replacement");}
        check_unused(&p)?;
        let slot=p.media_connections.iter_mut().find(|c|**c==*saved).context("Saved connection changed")?;
        *slot=next;
        p.media_http_trust.retain(|t|!t.instance.eq_ignore_ascii_case(&saved.instance));
        if let Some(t)=&reviewed.http_trust{p.media_http_trust.push(t.clone());}
        p.validate()?;
        if !ServiceRegistry::load_for_review(registry_base)?.services.contains(reviewed){bail!("Application connection changed during review");}
        crate::project::save_revision(project,revision,&p)
    })
    })
}
/// Resolve a set of explicitly chosen global providers without rewriting a
/// matching legacy project connection or widening its scope. Conflicts fail
/// atomically. New providers are whole-service scopes; existing selections
/// and existing project trust are untouched.
pub fn attach_services(existing:&[ConnectionSettings],trust:&[HttpTrust],selected:&[RegisteredService])->Result<(Vec<ConnectionSettings>,Vec<HttpTrust>)>{
    let mut connections=existing.to_vec();let mut authorizations=trust.to_vec();
    for entry in selected{
        let c=entry.connection()?;
        if let Some(old)=connections.iter().find(|v|v.instance.eq_ignore_ascii_case(&c.instance)){
            if ServiceProfile::from_connection(old)!=entry.profile{bail!("Configured service conflicts with saved project connection; inspect explicitly");}
            continue;
        }
        if let Some(t)=&entry.http_trust{authorizations.push(t.clone());}
        connections.push(c);
    }
    validate_connections(&connections)?;validate_http_trust(&authorizations,&connections)?;
    Ok((connections,authorizations))
}
/// Apply explicitly reviewed provider membership. Existing snapshots are
/// retained exactly unless the owner explicitly selects their entire service.
/// Removed providers with observation/provenance evidence are refused.
pub fn reconcile_services(existing:&[ConnectionSettings],trust:&[HttpTrust],registry:&ServiceRegistry,selected:&std::collections::BTreeSet<String>,whole:&std::collections::BTreeSet<String>,protected:&std::collections::BTreeSet<String>)->Result<(Vec<ConnectionSettings>,Vec<HttpTrust>)>{
    registry.validate()?;validate_connections(existing)?;validate_http_trust(trust,existing)?;
    if !whole.is_subset(selected){bail!("Whole service selection must belong to selected providers");}
    let mut next=Vec::new();let mut next_trust=Vec::new();
    for old in existing{
        let id=old.instance.to_ascii_lowercase();
        if !selected.contains(&id){
            if protected.contains(&id){bail!("Provider has saved observation or archive evidence; keep its historical connection");}
            continue;
        }
        let mut c=old.clone();if whole.contains(&id){c.scope=Scope::All;}
        next.push(c);
        next_trust.extend(trust.iter().filter(|t|t.matches(old)).cloned());
    }
    for id in selected{
        if next.iter().any(|c|c.instance.to_ascii_lowercase()==*id){continue;}
        let entry=registry.services.iter().find(|v|v.profile.instance.to_ascii_lowercase()==*id).context("Selected service is no longer configured")?;
        if !whole.contains(id){bail!("New provider requires an explicit whole-service selection before refinement");}
        let c=entry.connection()?;
        if let Some(t)=&entry.http_trust{next_trust.push(t.clone());}
        next.push(c);
    }
    validate_connections(&next)?;validate_http_trust(&next_trust,&next)?;Ok((next,next_trust))
}
fn valid_component(c:&str)->bool{
    if c.is_empty()||c=="."||c==".."||c.ends_with('.')||c.ends_with(' ')||
        c.chars().any(|x|x.is_control()||"<>:\"\\|?*".contains(x)){return false;}
    let stem=c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    !matches!(stem.as_str(),"CON"|"PRN"|"AUX"|"NUL"|"CONIN$"|"CONOUT$")
        &&!["COM","LPT"].iter().any(|p|stem.strip_prefix(p).is_some_and(|s|matches!(s,"1"|"2"|"3"|"4"|"5"|"6"|"7"|"8"|"9"|"¹"|"²"|"³")))
}
// POSIX roots are case-sensitive; Windows drive/UNC roots are not.
fn remote(path:&str)->Result<(String,Vec<String>,bool)>{
    let normalized=path.replace('\\',"/");
    let (prefix,rest,fold)=if let Some(s)=normalized.strip_prefix("//"){
        ("//".to_owned(),s,true)
    }else if normalized.as_bytes().get(1)==Some(&b':')&&normalized.as_bytes().first().is_some_and(|c|c.is_ascii_alphabetic())&&normalized.as_bytes().get(2)==Some(&b'/'){
        (normalized[..2].to_ascii_lowercase(),&normalized[3..],true)
    }else if let Some(s)=normalized.strip_prefix('/'){("/".to_owned(),s,false)}
    else{bail!("Remote path must be absolute");};
    let rest=rest.trim_end_matches('/');
    let parts:Vec<String>=if rest.is_empty(){vec![]}else{rest.split('/').map(str::to_owned).collect()};
    if parts.iter().any(|c|!valid_component(c))||(prefix=="//"&&parts.len()<2){bail!("Unsafe remote path component");}
    Ok((prefix,parts,fold))
}
fn equal(a:&str,b:&str,fold:bool)->bool{if fold{a.to_lowercase()==b.to_lowercase()}else{a==b}}
pub fn path_within(path:&str,root:&str)->Result<bool>{
    let(p,a,fold)=remote(path)?;let(q,b,other)=remote(root)?;
    Ok(p==q&&fold==other&&b.len()<=a.len()&&b.iter().zip(&a).all(|(x,y)|equal(x,y,fold)))
}
/// Compute component-relative depths using one parsed root for a batch of GUI paths.
/// Invalid or unrelated paths have no relative depth; same-root paths have depth zero.
pub fn relative_media_depths<'a>(root:&str,paths:impl IntoIterator<Item=&'a str>)->Result<Vec<Option<usize>>>{
    let (prefix,root_parts,fold)=remote(root)?;
    Ok(paths.into_iter().map(|path|{
        let (p,parts,other)=remote(path).ok()?;
        if prefix!=p||fold!=other||root_parts.len()>parts.len()||
            !root_parts.iter().zip(&parts).all(|(a,b)|equal(a,b,fold)){return None;}
        Some(parts.len()-root_parts.len())
    }).collect())
}
/// Index advertised roots by normalized component sequence; longest matching root wins.
pub fn library_root_indices(roots:&[String],paths:&[Option<String>])->Result<Vec<Option<usize>>>{
    let mut index=HashMap::new();
    for (i,root) in roots.iter().enumerate(){
        let (prefix,mut parts,fold)=remote(root)?;
        if fold{for part in &mut parts{*part=part.to_lowercase();}}
        if index.insert((prefix,parts),i).is_some(){bail!("Duplicate advertised root");}
    }
    Ok(paths.iter().map(|path|{
        let (prefix,mut parts,fold)=remote(path.as_deref()?).ok()?;
        if fold{for part in &mut parts{*part=part.to_lowercase();}}
        loop{
            if let Some(i)=index.get(&(prefix.clone(),parts.clone())){return Some(*i);}
            if parts.pop().is_none(){return None;}
        }
    }).collect())
}
pub(crate) fn same_root(a:&str,b:&str)->Result<bool>{Ok(path_within(a,b)?&&path_within(b,a)?)}
pub(crate) fn relative_file_path(parent:&str,relative:&str)->Result<String>{
    remote(parent)?;
    let rel=relative.replace('\\',"/");
    if rel.split('/').any(|part|!valid_component(part)){bail!("Unsafe relative media file path");}
    let joined=format!("{}/{}",parent.replace('\\',"/").trim_end_matches('/'),rel);
    remote(&joined)?;Ok(joined)
}
fn base_url(s:&str)->Result<()>{
    if s.len()>2048{bail!("Server URL exceeds length limit");}
    let rest=s.strip_prefix("https://").or_else(||s.strip_prefix("http://")).context("Use http:// or https://")?;
    if s.trim()!=s||s.chars().any(|c|c.is_whitespace()||c.is_control()||matches!(c,'@'|'?'|'#'|'\\'|'%')){bail!("URL must not contain credentials, query, fragment or escaped components");}
    let mut parts=rest.split('/');
    let host=parts.next().unwrap_or("");
    if host.is_empty()||host.chars().any(|c|!c.is_ascii_alphanumeric()&&!".-:[]".contains(c)){bail!("Invalid server address");}
    if parts.any(|p|p==".."||p=="."||p.chars().any(|c|!c.is_ascii_alphanumeric()&&!"-._~".contains(c))){bail!("Invalid URL base path");}
    Ok(())
}
impl ConnectionSettings{
    pub fn validate(&self)->Result<()>{
        if self.instance.is_empty()||self.instance.len()>64||!self.instance.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'||b==b'_'){bail!("Use a unique instance ID containing letters, numbers, dash or underscore");}
        base_url(&self.base_url)?;
        if let Scope::Hierarchy(rules)=&self.scope{rules.validate()?;}
        if let Scope::Selected{roots,parent_ids}|Scope::Paths{roots,parent_ids,..}|Scope::PathRules{roots,parent_ids,..}=&self.scope{
            if roots.len()>256||parent_ids.len()>20_000||(roots.is_empty()&&parent_ids.is_empty()){bail!("Choose at least one root or library ID within scope limits");}
            let mut seen=HashSet::new();
            for root in roots{
                let(prefix,parts,fold)=remote(root)?;
                let key=if fold{format!("{prefix}/{}",parts.join("/").to_lowercase())}else{format!("{prefix}/{}",parts.join("/"))};
                if !seen.insert(key){bail!("Repeated selected root");}
            }
            // Canonical order makes membership logarithmic, and reordering
            // a typed ID list cannot create a new scope identity.
            if parent_ids.first()==Some(&0)||parent_ids.windows(2).any(|pair|pair[0]>=pair[1]){bail!("Selected library IDs must be positive, distinct and sorted");}
        }
        if let Scope::Paths{roots,paths,..}|Scope::PathRules{roots,paths,..}=&self.scope{
            if paths.is_empty()||paths.len()>256||paths.windows(2).any(|p|p[0]>=p[1]){bail!("Choose distinct sorted media paths within scope limits");}
            let mut keys=HashSet::new();
            for path in paths{
                let (prefix,parts,fold)=remote(path)?;
                let key=if fold{format!("{prefix}/{}",parts.join("/").to_lowercase())}else{format!("{prefix}/{}",parts.join("/"))};
                if !keys.insert(key){bail!("Duplicate included path identity");}
                if !roots.is_empty()&&!roots.iter().any(|r|path_within(path,r).unwrap_or(false)){bail!("Selected path outside selected roots");}
            }
        }
        if let Scope::PathRules{paths,excluded,..}=&self.scope{
            if excluded.is_empty()||excluded.len()>256||excluded.windows(2).any(|p|p[0]>=p[1]){bail!("Choose distinct sorted excluded paths");}
            let mut keys=HashSet::new();
            for path in excluded{
                let (prefix,parts,fold)=remote(path)?;
                let key=if fold{format!("{prefix}/{}",parts.join("/").to_lowercase())}else{format!("{prefix}/{}",parts.join("/"))};
                if !keys.insert(key){bail!("Duplicate excluded path identity");}
                if !paths.iter().any(|p|path_within(path,p).unwrap_or(false)&&!same_root(path,p).unwrap_or(false)){
                    bail!("Excluded path must be strictly inside an included path");
                }
                if paths.iter().any(|p|same_root(path,p).unwrap_or(false)){bail!("Path cannot be both included and excluded");}
            }
        }
        let mut roots=HashSet::new();
        for m in &self.mappings{
            let (prefix,parts,fold)=remote(&m.remote_root)?;
            let key=if fold{format!("{prefix}/{}",parts.join("/").to_lowercase())}else{format!("{prefix}/{}",parts.join("/"))};
            if !roots.insert(key)||!m.local_root.is_absolute()||m.local_root.components().any(|c|matches!(c,std::path::Component::ParentDir)){bail!("Mapping root repeated or local root not absolute");}
        }
        Ok(())
    }
    pub(crate) fn allows_parent_file(&self,parent_id:u64,path:&str)->Result<bool>{
        match &self.scope{
            Scope::All|Scope::Hierarchy(_)=>Ok(true),
            Scope::Selected{roots,parent_ids}|Scope::Paths{roots,parent_ids,..}|Scope::PathRules{roots,parent_ids,..}=>{
                if !parent_ids.is_empty()&&parent_ids.binary_search(&parent_id).is_err(){return Ok(false);}
                remote(path)?;
                if roots.is_empty(){return Ok(true);}
                for root in roots{if path_within(path,root)?{return Ok(true);}}
                Ok(false)
            }
        }
    }
    pub(crate) fn allows_file(&self,parent_id:u64,path:&str)->Result<bool>{
        if !self.allows_parent_file(parent_id,path)?{return Ok(false);}
        if let Scope::Hierarchy(rules)=&self.scope{remote(path)?;return Ok(rules.path_selected(parent_id,path));}
        if let Scope::Paths{paths,..}|Scope::PathRules{paths,..}=&self.scope{
            let mut depth=0usize;
            for selected in paths{if path_within(path,selected)?{depth=depth.max(remote(selected)?.1.len()+1);}}
            if depth==0{return Ok(false);}
            if let Scope::PathRules{excluded,..}=&self.scope{
                for selected in excluded{if path_within(path,selected)?&&remote(selected)?.1.len()+1>=depth{return Ok(false);}}
            }
            return Ok(true);
        }
        Ok(true)
    }
    pub fn map_path(&self,path:&str)->Result<PathBuf>{
        self.validate()?;
        self.map_path_validated(path)
    }
    // Only called after full settings validation at an inventory boundary.
    pub(crate) fn map_path_validated(&self,path:&str)->Result<PathBuf>{Ok(self.map_path_and_root_validated(path)?.0)}
    pub(crate) fn map_path_and_root_validated(&self,path:&str)->Result<(PathBuf,&Path)>{
        let (prefix,parts,fold)=remote(path)?;
        let mut best=None;
        for m in &self.mappings{
            let (mp,root,mfold)=remote(&m.remote_root)?;
            if fold==mfold&&prefix==mp&&root.len()<=parts.len()&&root.iter().zip(&parts).all(|(a,b)|equal(a,b,fold))
                &&best.as_ref().is_none_or(|(n,_)|root.len()>*n){
                best=Some((root.len(),&m.local_root));
            }
        }
        let (n,local)=best.context("No path mapping matches media file")?;
        if n==parts.len(){bail!("Mapped path is a root, not a file");}
        let mut result=local.clone();for c in &parts[n..]{result.push(c);}
        Ok((result,local.as_path()))
    }
}
pub fn validate_connections(c:&[ConnectionSettings])->Result<()>{
    let mut ids=HashSet::new();for v in c{v.validate()?;if !ids.insert(v.instance.to_ascii_lowercase()){bail!("Duplicate media instance ID");}}Ok(())
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn longest_component_mapping_and_secret_free_settings(){
        let t=tempfile::tempdir().unwrap();
        let c=ConnectionSettings{instance:"tv-main".into(),service:Service::Sonarr,base_url:"https://host:8989/sonarr".into(),scope:Scope::All,mappings:vec![
            Mapping{remote_root:"/tv".into(),local_root:t.path().join("all")},
            Mapping{remote_root:"/tv/special".into(),local_root:t.path().join("special")},
            Mapping{remote_root:"C:/Media".into(),local_root:t.path().join("win")}]};
        assert_eq!(c.map_path("/tv/special/Show.mkv").unwrap(),t.path().join("special/Show.mkv"));
        assert_eq!(c.map_path("c:\\MEDIA\\Show.mkv").unwrap(),t.path().join("win/Show.mkv"));
        for bad in ["/tv2/Show.mkv","/TV/Show.mkv","/tv/../secret","/tv/CON.txt","/tv/a:stream","/tv"]{assert!(c.map_path(bad).is_err(),"{bad}");}
        let mut c=c;c.base_url="http://host?apikey=secret".into();assert!(c.validate().is_err());
    }
}

#[cfg(test)]
#[test]
fn http_authorization_is_endpoint_bound_not_scope_bound(){
    let mut c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"http://example.invalid:8989".into(),scope:Scope::All,mappings:vec![]};
    let trust=HttpTrust::for_connection(&c);
    assert!(trust.matches(&c));
    c.scope=Scope::Selected{roots:vec![],parent_ids:vec![1]};
    assert!(trust.matches(&c));
    c.service=Service::Radarr;assert!(!trust.matches(&c));
    c.service=Service::Sonarr;c.base_url="http://example.invalid:7878".into();assert!(!trust.matches(&c));
    assert!(validate_http_trust(&[trust],&[c]).is_err());
}

#[cfg(test)]
#[test]
fn service_profile_is_scope_free_and_non_overwriting(){
    let t=tempfile::tempdir().unwrap();
    let c=ConnectionSettings{instance:"test".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::Selected{roots:vec![],parent_ids:vec![7]}};
    let profile=ServiceProfile::from_connection(&c);let path=t.path().join("service.json");
    profile.save_new(&path).unwrap();
    let raw=std::fs::read_to_string(&path).unwrap();assert!(!raw.contains("scope"));assert!(!raw.contains("trust"));assert!(!raw.contains("key"));
    let restored=ServiceProfile::load(&path).unwrap().connection().unwrap();
    assert_eq!(restored.scope,Scope::All);assert_eq!(restored.base_url,c.base_url);
    assert!(profile.save_new(&path).is_err());assert_eq!(std::fs::read_to_string(&path).unwrap(),raw);
}

#[cfg(test)]
#[test]
fn discovery_root_grouping_is_component_aware(){
    let roots=vec!["Z:/tv".into(),"Z:/tv/special".into(),"/music".into()];
    let paths=vec![Some("z:/TV/show".into()),Some("Z:/tv/special/show".into()),Some("Z:/tv2/show".into()),Some("/Music/artist".into()),None];
    assert_eq!(library_root_indices(&roots,&paths).unwrap(),vec![Some(0),Some(1),None,None,None]);
}

#[cfg(test)]
#[test]
fn mapping_recovery_uses_actual_remote_prefix_not_local_overlap(){
    let t=tempfile::tempdir().unwrap();let root=t.path();
    let c=ConnectionSettings{instance:"test".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:Scope::All,mappings:vec![Mapping{remote_root:"/tv".into(),local_root:root.into()},Mapping{remote_root:"/other".into(),local_root:root.join("show")}]};
    c.validate().unwrap();
    let (file,selected_root)=c.map_path_and_root_validated("/tv/show/episode.mkv").unwrap();
    assert_eq!(file,root.join("show/episode.mkv"));assert_eq!(selected_root,root);
}

#[cfg(test)]
#[test]
fn relative_media_depths_match_component_scope(){
    let paths=["z:/TV/Show","Z:/tv/show/Season 1","Z:/tv/Show/Season 1/a.mkv","Z:/tv/Show2/a.mkv","Z:/tv/Show/../secret","/tv/Show/a"];
    let depths=relative_media_depths("Z:/tv/Show",paths).unwrap();
    assert_eq!(depths,vec![Some(0),Some(1),Some(2),None,None,None]);
    for (path,depth) in paths.into_iter().zip(depths){assert_eq!(depth.is_some(),path_within(path,"Z:/tv/Show").unwrap_or(false));}
    assert_eq!(relative_media_depths("/tv/Show",["/tv/show/a","/tv/Show/a"]).unwrap(),vec![None,Some(1)]);
    assert_eq!(relative_media_depths("//SERVER/share",["//server/SHARE/a","//server/share2/a"]).unwrap(),vec![Some(1),None]);
    assert!(relative_media_depths("relative",["/tv"]).is_err());
}

#[cfg(test)]
#[test]
fn per_user_service_profile_library_is_explicit_and_non_overwriting(){
    let t=tempfile::tempdir().unwrap();
    assert!(service_profile_library(t.path(),false).is_err());
    assert!(!t.path().join("DiscArchiveStudio").exists());
    let dir=service_profile_library(t.path(),true).unwrap();
    assert_eq!(dir,t.path().join("DiscArchiveStudio").join("ServiceProfiles"));
    assert_eq!(service_profile_library(t.path(),false).unwrap(),dir);
    let c=ConnectionSettings{instance:"test".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),mappings:vec![],scope:Scope::Selected{roots:vec![],parent_ids:vec![7]}};
    let profile=ServiceProfile::from_connection(&c);let path=dir.join("test-Sonarr.json");
    profile.save_new(&path).unwrap();
    assert_eq!(ServiceProfile::load(&path).unwrap().connection().unwrap().scope,Scope::All);
    let before=std::fs::read(&path).unwrap();
    assert!(profile.save_new(&path).is_err());assert_eq!(std::fs::read(&path).unwrap(),before);
    let blocked=tempfile::tempdir().unwrap();std::fs::write(blocked.path().join("DiscArchiveStudio"),b"existing").unwrap();
    assert!(service_profile_library(blocked.path(),true).is_err());
    assert_eq!(std::fs::read(blocked.path().join("DiscArchiveStudio")).unwrap(),b"existing");
    assert!(service_profile_library(Path::new("relative"),true).is_err());
}

#[cfg(test)]
#[test]
fn legacy_registry_merge_is_atomic_and_never_promotes_http_trust(){
    let c=ConnectionSettings{instance:"legacy".into(),service:Service::Sonarr,base_url:"http://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut legacy=ServiceRegistry::default();
    let mut entry=RegisteredService::from_connection(&c);entry.http_trust=Some(HttpTrust::for_connection(&c));
    legacy.upsert(entry,false).unwrap();
    let empty=ServiceRegistry::default();
    let merged=empty.merge_legacy_profiles(&legacy).unwrap();
    assert_eq!(merged.services.len(),1);assert!(merged.services[0].http_trust.is_none());
    assert_eq!(merged.merge_legacy_profiles(&legacy).unwrap(),merged);
    let mut conflict=c.clone();conflict.base_url="http://localhost:8990".into();
    let mut other=ServiceRegistry::default();other.upsert(RegisteredService::from_connection(&conflict),false).unwrap();
    assert!(merged.merge_legacy_profiles(&other).is_err());assert!(empty.services.is_empty());
}
#[test]
fn application_registry_is_scope_free_revision_guarded_and_conflict_safe(){
    let t=tempfile::tempdir().unwrap();let base=t.path();
    let old=ServiceRegistry::load(base).unwrap();assert!(old.services.is_empty());
    assert!(!base.join("DiscArchiveStudio").exists());
    let c=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::Selected{roots:vec!["/music".into()],parent_ids:vec![7]}};
    let mut entry=RegisteredService::from_connection(&c);entry.http_trust=Some(HttpTrust::for_connection(&c));
    let mut next=old.clone();next.upsert(entry.clone(),false).unwrap();
    ServiceRegistry::save(base,&old,&next).unwrap();assert_eq!(ServiceRegistry::load(base).unwrap(),next);
    assert!(ServiceRegistry::save(base,&old,&old).is_err());
    let (attached,trust)=attach_services(&[],&[],&next.services).unwrap();assert!(attached[0].scope.is_all());assert_eq!(trust.len(),1);
    let (attached,trust)=attach_services(&[c.clone()],&[],&next.services).unwrap();assert_eq!(attached,vec![c.clone()]);assert!(trust.is_empty());
    let mut changed=entry.clone();changed.profile.base_url="http://other.invalid".into();
    assert!(changed.connection().is_err());changed.http_trust=None;
    assert!(next.upsert(changed.clone(),false).is_err());
    assert!(attach_services(&[c],&[],&[changed.clone()]).is_err());
    next.upsert(changed,true).unwrap();assert!(next.services[0].http_trust.is_none());
    let json=std::fs::read_to_string(base.join("DiscArchiveStudio/services.json")).unwrap();
    assert!(!json.contains("parent_ids")&&!json.contains("api_key")&&!json.contains("scope"));
}

#[cfg(test)]
#[test]
fn hierarchy_root_reset_preserves_listed_owner_outside_path_exceptions(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,Some("/tv/show"),selected);
        rules.set_path(7,"/tv/show/season",!selected);
        rules.set_path(7,"/other/explicit",!selected);
        rules.set_root("/tv",selected,&[7]);
        assert!(!rules.parents.contains_key(&7));
        assert_eq!(rules.path_selected(7,"/tv/show/season/new.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/other/explicit/new.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/other/ordinary/new.mkv"),selected);
        assert!(!rules.root_has_path_exceptions("/tv"));
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_shared_owner_and_path_checkbox_states_preserve_mixed_inheritance(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_root("/media/TV/Season",!selected,&[]);
        assert_eq!(rules.parent_checkbox_state(7,Some("/media/TV")),(selected,true));
        assert_eq!(rules.path_checkbox_state(7,"/media/TV"),(selected,true));
        rules.set_path(7,"/media/TV",selected);
        assert_eq!(rules.parent_checkbox_state(7,Some("/media/TV")),(selected,false));
        assert_eq!(rules.path_checkbox_state(7,"/media/TV"),(selected,false));
        rules.set_path(7,"/media/TV/Season/Extra",!selected);
        assert_eq!(rules.parent_checkbox_state(7,Some("/media/TV")),(selected,true));
        assert_eq!(rules.path_checkbox_state(7,"/media/TV/Season"),(selected,true));
        assert_eq!(rules.path_checkbox_state(7,"/media/TV2"),(selected,false));
        assert_eq!(rules.path_checkbox_state(8,"/media/TV/Season"),(!selected,false));
        rules.set_parent(7,Some("/media/TV"),!selected);
        assert_eq!(rules.parent_checkbox_state(7,Some("/media/TV")),(!selected,false));
        assert_eq!(rules.path_checkbox_state(7,"/media/TV"),(!selected,false));
        assert_eq!(rules.parent_checkbox_state(7,None),(!selected,false));
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let restored:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored.parent_checkbox_state(7,Some("/media/TV")),(!selected,false));
        assert_eq!(restored.path_checkbox_state(7,"/media/TV"),(!selected,false));
    }
}
#[cfg(test)]
#[test]
fn hierarchy_shared_root_checkbox_state_covers_all_exception_sources(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        let owners=[(7,"/media/TV/Show"),(8,"/media/TV2/Show")];
        let check=|rules:&HierarchyRules,root:&str|{
            let effective=rules.root_selected(root);
            let partial=rules.root_has_path_exceptions(root)||
                rules.roots.iter().any(|(p,v)|*v!=effective&&path_within(p,root).unwrap_or(false))||
                owners.iter().any(|(id,p)|rules.root_has_listed_owner_exception(*id,p,root));
            assert_eq!(rules.root_checkbox_state(root,owners.iter().copied()),(effective,partial));
            (effective,partial)
        };
        assert_eq!(check(&rules,"/media/TV"),(selected,false));
        rules.set_root("/media/TV/Season",!selected,&[]);
        assert_eq!(check(&rules,"/media/TV"),(selected,true));
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(check(&rules,"/media/TV"),(selected,false));
        rules.set_path(9,"/media/TV/Unloaded",!selected);
        assert_eq!(check(&rules,"/media/TV"),(selected,true));
        rules.set_root("/media/TV",selected,&[]);
        rules.set_parent(7,None,!selected);
        assert_eq!(check(&rules,"/media/TV"),(selected,true));
        assert_eq!(check(&rules,"/media/TV2"),(selected,false));
        rules.set_path(7,"/media/TV/Show",selected);
        assert_eq!(check(&rules,"/media/TV"),(selected,false));
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_listed_root_single_reset_matches_previous_two_pass_selection(){
    // Reference the previous implementation, including its second owner reset.
    fn reference(rules:&mut HierarchyRules,root:&str,selected:bool,owners:&[(u64,&str)]){
        let mut descendants=Vec::new();
        let mut covering=Vec::new();
        for &(id,folder) in owners{
            if path_within(folder,root).unwrap_or(false){descendants.push(id);}
            else if path_within(root,folder).unwrap_or(false){covering.push((id,folder));}
        }
        rules.set_root(root,selected,&descendants);
        for (id,folder) in covering{
            if let Some(default)=rules.parents.get(&id).copied(){
                let known=rules.paths.get(&id).is_some_and(|paths|
                    paths.keys().any(|p|path_within(folder,p).unwrap_or(false)));
                if !known{rules.paths.entry(id).or_default().insert(folder.to_owned(),default);}
            }
            if rules.parents.contains_key(&id)||rules.path_selected(id,root)!=selected{
                rules.set_path(id,root,selected);
            }
        }
    }
    for selected in [true,false]{
        for folder in ["/media/TV","D:/Media","//server/share/TV"]{
            let root=format!("{folder}/Season");
            let sibling=format!("{folder}/Other");
            let inner=format!("{root}/Extra");
            let owners=[(7,folder),(8,folder),(9,inner.as_str()),(10,sibling.as_str()),(11,folder)];
            let mut rules=HierarchyRules::new(!selected);
            rules.set_parent(7,None,!selected);
            rules.set_parent(8,Some(folder),selected);
            rules.set_path(8,&inner,!selected);
            rules.set_parent(9,Some(&inner),!selected);
            rules.set_parent(10,None,!selected);
            rules.set_root(&inner,selected,&[]);
            rules.set_path(11,&sibling,selected);
            let mut expected=rules.clone();
            for choice in [selected,!selected,selected]{
                reference(&mut expected,&root,choice,&owners);
                rules.set_listed_root(&root,choice,owners.iter().copied());
                assert_eq!(rules,expected);
                rules.validate().unwrap();
            }
            let restored:HierarchyRules=serde_json::from_slice(&serde_json::to_vec(&rules).unwrap()).unwrap();
            assert_eq!(restored,expected);
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_does_not_hide_unrelated_empty_owner_map(){
    for selected in [true,false]{
        for (folder,child,other) in [
            ("/media/TV","/media/TV/Child","/media/TV2"),
            ("D:/Media","d:/MEDIA/Child","E:/Media"),
            ("//Server/Share/TV","//server/share/tv/Child","//Server/Share2/TV")]{
            let mut rules=HierarchyRules::new(selected);
            rules.set_path(7,child,!selected);
            rules.set_path(8,other,!selected);
            rules.paths.insert(9,Default::default());
            rules.set_root(folder,selected,&[]);
            assert!(!rules.paths.contains_key(&7));
            assert_eq!(rules.path_selected(8,other),!selected);
            assert!(rules.paths.get(&9).unwrap().is_empty());
            assert!(rules.validate().is_err());
            rules.paths.remove(&9);
            rules.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_path_edit_removes_only_edited_empty_owner_map(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        for id in 1..=2048{
            rules.set_path(id,&format!("/media/Owner{id}"),!selected);
        }
        let before=rules.paths.clone();
        rules.set_path(7,"/media/Owner7",selected);
        assert!(!rules.paths.contains_key(&7));
        assert_eq!(rules.paths.len(),2047);
        for (id,paths) in &before{
            if *id!=7{assert_eq!(rules.paths.get(id),Some(paths));}
        }
        rules.set_path(7,"/media/Owner7",!selected);
        assert_eq!(rules.paths,before);
        rules.validate().unwrap();
        // An unrelated invalid empty map must not be silently repaired by
        // editing a different owner. Validation should still reject it.
        rules.paths.insert(2049,Default::default());
        rules.set_path(7,"/media/Owner7",selected);
        assert!(rules.paths.get(&2049).unwrap().is_empty());
        assert!(rules.validate().is_err());
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_mixed_state_single_pass_matches_reference(){
    for selected in [true,false]{
        for (folder,alias,other) in [
            ("/media/TV","/media/TV","/media/tv"),
            ("D:/Media","d:/MEDIA","E:/Media"),
            ("//Server/Share/TV","//server/share/tv","//Server/Share2/TV")]{
            let child=format!("{alias}/Child");
            let inner=format!("{child}/Inner");
            let sibling=format!("{folder}2/Child");
            let outside=format!("{other}/Child");
            let mut rules=HierarchyRules::new(selected);
            rules.set_parent(7,None,selected);
            rules.set_path(7,folder,!selected);
            rules.set_path(7,&child,selected);
            rules.set_path(7,&inner,!selected);
            rules.set_path(8,&outside,!selected);
            rules.set_path(9,&sibling,!selected);
            rules.set_root(&inner,!selected,&[]);
            for _ in 0..2{
                for p in [folder,alias,child.as_str(),inner.as_str(),sibling.as_str(),outside.as_str(),other,"relative"]{
                    for effective in [true,false]{
                        let reference=rules.paths.iter().any(|(&id,paths)|{
                            paths.iter().any(|(candidate,value)|*value!=effective&&path_within(candidate,p).unwrap_or(false))||
                            (paths.keys().any(|candidate|path_within(p,candidate).unwrap_or(false))&&rules.path_selected(id,p)!=effective)
                        });
                        assert_eq!(rules.root_has_path_exceptions_at(p,effective),reference);
                    }
                }
                rules.set_root(&child,selected,&[]);
                rules.set_path(8,folder,!selected);
            }
            rules.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_path_mixed_state_matches_component_reference(){
    for selected in [true,false]{
        for (folder,alias,other) in [
            ("/media/TV","/media/TV","/media/tv"),
            ("D:/Media","d:/MEDIA","E:/Media"),
            ("//Server/Share/TV","//server/share/tv","//Server/Share2/TV")]{
            let child=format!("{alias}/Child");
            let inner=format!("{child}/Inner");
            let sibling=format!("{folder}2/Child");
            let outside=format!("{other}/Child");
            let mut rules=HierarchyRules::new(selected);
            rules.set_root(&child,!selected,&[]);
            rules.set_root(&inner,selected,&[]);
            rules.set_root(&outside,!selected,&[]);
            rules.set_path(7,&inner,!selected);
            rules.set_parent(8,None,selected);
            rules.set_path(8,&child,!selected);
            rules.set_path(8,&inner,selected);
            rules.set_path(8,&sibling,!selected);
            rules.set_path(8,&outside,!selected);
            for _ in 0..2{
                for id in [7,8,9]{
                    for p in [folder,alias,child.as_str(),inner.as_str(),sibling.as_str(),outside.as_str(),other,"relative"]{
                        let effective=rules.path_selected(id,p);
                        let strict=|candidate:&str|path_within(candidate,p).unwrap_or(false)&&!same_root(candidate,p).unwrap_or(false);
                        let reference=rules.paths.get(&id).is_some_and(|paths|paths.iter().any(|(p,v)|*v!=effective&&strict(p)))||
                            (!rules.parents.contains_key(&id)&&rules.roots.keys().any(|p|strict(p)&&rules.path_selected(id,p)!=effective));
                        assert_eq!(rules.path_checkbox_state(id,p),(effective,reference));
                    }
                }
                rules.set_path(7,folder,selected);
                rules.set_path(8,folder,selected);
            }
            rules.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_covering_compaction_preserves_other_path_namespaces(){
    for selected in [true,false]{
        for (folder,alias,unrelated) in [
            ("/media/TV","/media/TV",["/media/tv/First","/media/TV2/First","/Media/TV/First"]),
            ("D:/Media","d:/MEDIA",["E:/Media/First","D:/Media2/First","/Media/First"]),
            ("//Server/Share/TV","//server/share/tv",["//Server/Share2/TV/First","//Server2/Share/TV/First","//Server/Share/TV2/First"])]{
            let first=format!("{alias}/First");
            let root=format!("{folder}/Second");
            let mut rules=HierarchyRules::new(!selected);
            rules.set_parent(7,None,selected);
            rules.set_path(7,&first,selected);
            for p in unrelated{rules.set_path(7,p,selected);}
            rules.set_listed_root(&root,selected,[(7,folder)]);
            let paths=rules.paths.get(&7).unwrap();
            assert_eq!(paths.len(),4);
            assert_eq!(paths.get(folder),Some(&selected));
            assert!(!paths.contains_key(&first));
            for p in unrelated{assert_eq!(paths.get(p),Some(&selected));}
            rules.validate().unwrap();
            for p in unrelated{
                rules.set_root(p,!selected,&[]);
                assert_eq!(rules.path_selected(7,p),!selected);
                assert_eq!(rules.path_selected(7,&first),selected);
            }
            rules.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_new_covering_membership_compacts_only_redundant_descendants(){
    for selected in [true,false]{
        for (folder,alias,other) in [("/media/TV","/media/TV","/media/TV2"),
            ("D:/Media","d:/MEDIA","D:/Media2"),
            ("//SERVER/Share/TV","//server/share/tv","//server/share/TV2")]{
            let first=format!("{alias}/First");
            let second=format!("{alias}/Second");
            let contrary=format!("{alias}/Contrary");
            let restored=format!("{contrary}/Restored");
            let third=format!("{folder}/Third");
            let mut rules=HierarchyRules::new(!selected);
            rules.set_parent(7,None,selected);
            rules.set_parent(8,None,selected);
            for p in [&first,&second]{rules.set_path(7,p,selected);}
            rules.set_path(7,&contrary,!selected);
            rules.set_path(7,&restored,selected);
            rules.set_path(7,other,selected);
            rules.set_path(8,&first,selected);
            assert_eq!(rules.paths.get(&7).unwrap().len(),5);
            rules.set_listed_root(&third,selected,[(7,folder)]);
            let paths=rules.paths.get(&7).unwrap();
            assert_eq!(paths.len(),4);
            assert!(paths.contains_key(folder));
            assert!(!paths.contains_key(&first));
            assert!(!paths.contains_key(&second));
            assert_eq!(paths.get(&contrary),Some(&!selected));
            assert_eq!(paths.get(&restored),Some(&selected));
            assert_eq!(paths.get(other),Some(&selected));
            assert_eq!(rules.paths.get(&8).unwrap().get(&first),Some(&selected));
            rules.validate().unwrap();
            let mut reopened:HierarchyRules=serde_json::from_slice(&serde_json::to_vec(&rules).unwrap()).unwrap();
            reopened.set_root(&first,!selected,&[]);
            assert_eq!(reopened.path_selected(7,&first),!selected);
            assert_eq!(reopened.path_selected(7,&second),selected);
            assert_eq!(reopened.path_selected(7,&contrary),!selected);
            assert_eq!(reopened.path_selected(7,&restored),selected);
            assert_eq!(reopened.path_selected(7,other),selected);
            reopened.set_root(&first,selected,&[]);
            assert_eq!(reopened.paths.get(&7).unwrap().len(),4);
            reopened.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_listed_covering_owner_retains_advertised_membership_across_sibling_resets(){
    for selected in [true,false]{
        for (folder,first,second,other) in [("/media/TV","/media/TV/Season1","/media/TV/Season2","/media/TV2"),
            ("D:/Media","d:/media/Season1","D:/MEDIA/Season2","D:/Media2"),
            ("//SERVER/Share/TV","//server/share/tv/Season1","//SERVER/SHARE/TV/Season2","//server/share/TV2")]{
            let mut rules=HierarchyRules::new(!selected);
            rules.set_parent(7,None,selected);
            rules.set_parent(8,None,selected);
            rules.set_listed_root(first,selected,[(7,folder)]);
            assert_eq!(rules.paths.get(&7).unwrap().len(),1);
            rules.set_listed_root(second,selected,[(7,folder)]);
            assert_eq!(rules.paths.get(&7).unwrap().len(),1);
            rules.validate().unwrap();
            let mut restored:HierarchyRules=serde_json::from_slice(&serde_json::to_vec(&rules).unwrap()).unwrap();
            restored.set_root(second,!selected,&[]);
            assert_eq!(restored.path_selected(7,second),!selected);
            assert_eq!(restored.path_selected(7,first),selected);
            assert_eq!(restored.path_selected(7,other),selected);
            assert_eq!(restored.path_selected(8,second),selected);
            restored.set_root(second,selected,&[]);
            assert_eq!(restored.paths.get(&7).unwrap().len(),1);
            restored.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_nested_listed_root_reset_preserves_covering_owner_outside_policy(){
    for selected in [true,false]{
        for (folder,root,sibling,inside) in [("/media/TV","/media/TV/Season","/media/TV/Other/file.mkv","/media/TV/Season/file.mkv"),
            ("D:/Media","d:/media/Season","D:/Media/Other/file.mkv","D:/MEDIA/SEASON/file.mkv"),
            ("//SERVER/Share/TV","//server/share/tv/Season","//server/share/TV/Other/file.mkv","//SERVER/SHARE/TV/SEASON/file.mkv")]{
            let mut rules=HierarchyRules::new(selected);
            rules.set_parent(7,None,!selected);
            rules.set_parent(8,None,!selected);
            assert_eq!(rules.root_checkbox_state(root,[(7,folder)]),(selected,true));
            rules.set_listed_root(root,selected,[(7,folder)]);
            assert_eq!(rules.root_checkbox_state(root,[(7,folder)]),(selected,false));
            assert_eq!(rules.path_selected(7,inside),selected);
            assert_eq!(rules.path_selected(7,sibling),!selected);
            assert_eq!(rules.path_selected(8,inside),!selected);
            rules.validate().unwrap();
            let mut restored:HierarchyRules=serde_json::from_slice(&serde_json::to_vec(&rules).unwrap()).unwrap();
            restored.set_listed_root(root,!selected,[(7,folder)]);
            assert_eq!(restored.path_selected(7,inside),!selected);
            restored.set_root(root,selected,&[]);
            assert_eq!(restored.path_selected(7,inside),selected);
            assert_eq!(restored.path_selected(7,sibling),!selected);
            assert_eq!(restored.path_selected(8,inside),!selected);
            restored.validate().unwrap();
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_nested_root_detects_covering_listed_owner_without_saved_path(){
    for selected in [true,false]{
        for (folder,root,sibling) in [("/media/TV","/media/TV/Season","/media/TV2"),
            ("D:/Media","d:/media/Season","D:/Media2"),
            ("//SERVER/Share/TV","//server/share/tv/Season","//server/share/TV2")]{
            let mut rules=HierarchyRules::new(selected);
            rules.set_parent(7,None,!selected);
            assert!(rules.root_has_listed_owner_exception(7,folder,root));
            assert_eq!(rules.root_checkbox_state(root,[(7,folder)]),(selected,true));
            assert_eq!(rules.root_checkbox_state(sibling,[(7,folder)]),(selected,false));
            assert_eq!(rules.root_checkbox_state(root,[(8,folder)]),(selected,false));
            rules.set_path(7,root,selected);
            assert_eq!(rules.root_checkbox_state(root,[(7,folder)]),(selected,false));
            rules.validate().unwrap();
            let restored:HierarchyRules=serde_json::from_slice(&serde_json::to_vec(&rules).unwrap()).unwrap();
            assert_eq!(restored.root_checkbox_state(root,[(7,folder)]),(selected,false));
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_listed_owner_batch_matches_individual_root_checks(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        let mut owners=Vec::new();
        for id in 1..=512{
            let folder=format!("/media/TV/Show{id:04}");
            rules.set_parent(id,Some(&folder),selected);
            owners.push((id,folder));
        }
        rules.set_parent(513,Some("//server/share/TV"),!selected);
        owners.push((513,"//SERVER/SHARE/tv".into()));
        rules.set_parent(514,Some("/media/TV2"),!selected);
        owners.push((514,"/media/TV2".into()));
        owners.push((515,"relative/invalid".into()));
        let check=|rules:&HierarchyRules,root:&str|{
            let effective=rules.root_selected(root);
            let expected=owners.iter().any(|(id,folder)|
                if path_within(folder,root).unwrap_or(false){rules.path_selected(*id,folder)!=effective}
                else if path_within(root,folder).unwrap_or(false){rules.path_selected(*id,root)!=effective}
                else{false});
            assert_eq!(rules.root_has_listed_owner_exceptions(root,
                owners.iter().map(|(id,folder)|(*id,folder.as_str()))),expected,"{root}");
            expected
        };
        assert!(!check(&rules,"/media/TV"));
        assert!(check(&rules,"/media/TV2"));
        assert!(check(&rules,"//server/share/TV"));
        rules.set_parent(512,Some("/media/TV/Show0512"),!selected);
        assert!(check(&rules,"/media/TV"));
        rules.set_path(512,"/media/TV/Show0512",selected);
        assert!(!check(&rules,"/media/TV"));
        assert!(!check(&rules,"/media/tv"));
        assert!(!check(&rules,"relative/invalid"));
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_partial_matches_reference_with_masked_covering_ancestors(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,Some("/media"),!selected);
        rules.set_path(7,"/media/TV",selected);
        for n in 0..512{
            rules.paths.entry(7).or_default().insert(format!("/media/TV/Show{n:04}"),selected);
        }
        rules.set_path(7,"/media/TV2/Show",!selected);
        assert!(!rules.root_has_path_exceptions("/media/TV"));
        assert!(rules.root_has_path_exceptions("/media"));
        rules.set_path(7,"/media/TV/Show0256/Season",!selected);
        assert!(rules.root_has_path_exceptions("/media/TV"));
        assert!(!rules.root_has_path_exceptions("/media/TV/Show0257"));
        rules.set_parent(8,Some("//server/share"),!selected);
        rules.set_path(8,"//SERVER/SHARE/TV",selected);
        assert!(!rules.root_has_path_exceptions("//server/share/tv"));
        assert!(rules.root_has_path_exceptions("//server/share/TV2"));
        rules.validate().unwrap();
        for path in ["/media","/media/TV","/media/TV/Show0256","/media/TV/Show0257",
            "/media/TV2","/media/tv","/other","//server/share/tv","//server/share/TV2"]{
            let effective=rules.root_selected(path);
            let expected=rules.paths.iter().any(|(&id,paths)|paths.keys().any(|p|{
                if path_within(p,path).unwrap_or(false){rules.path_selected(id,p)!=effective}
                else if path_within(path,p).unwrap_or(false){rules.path_selected(id,path)!=effective}
                else{false}
            }));
            assert_eq!(rules.root_has_path_exceptions(path),expected,"{path}");
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_folder_partial_matches_reference_for_exact_descendant_rules(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/Show"),selected);
        for n in 0..512{
            rules.paths.entry(7).or_default().insert(format!("/media/Show/Season{n:04}"),selected);
        }
        rules.set_path(7,"/media/Show2/Season",!selected);
        rules.validate().unwrap();
        assert!(!rules.path_partial(7,"/media/Show"));
        rules.set_path(7,"/media/Show/Season0256/Extra",!selected);
        assert!(rules.path_partial(7,"/media/Show"));
        assert!(rules.path_partial(7,"/media/Show/Season0256"));
        assert!(!rules.path_partial(7,"/media/Show/Season0257"));
        rules.set_root("//server/share/TV",selected,&[]);
        rules.set_root("//server/share/TV/Season",!selected,&[]);
        rules.set_path(8,"//SERVER/SHARE/TV/Season",selected);
        assert!(!rules.path_partial(8,"//server/share/TV"));
        assert!(rules.path_partial(9,"//server/share/TV"));
        rules.validate().unwrap();
        for (id,path) in [(7,"/media/Show"),(7,"/media/Show/Season0256"),
            (7,"/media/Show2"),(7,"/media/show"),(8,"//server/share/TV"),(9,"//server/share/TV")]{
            let effective=rules.path_selected(id,path);
            let differs=|p:&str|path_within(p,path).unwrap_or(false)&&
                !same_root(p,path).unwrap_or(false)&&rules.path_selected(id,p)!=effective;
            let expected=rules.paths.get(&id).is_some_and(|paths|paths.keys().any(|p|differs(p)))||
                (!rules.parents.contains_key(&id)&&rules.roots.keys().any(|p|differs(p)));
            assert_eq!(rules.path_partial(id,path),expected,"{id}: {path}");
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_owner_partial_matches_reference_for_large_exact_path_rules(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/Show"),selected);
        for n in 0..1024{
            rules.set_path(7,&format!("/other/Show{n:04}"),selected);
        }
        rules.validate().unwrap();
        assert!(!rules.parent_partial(7,Some("/media/Show")));
        rules.set_path(7,"/other/Show0512/Season",!selected);
        assert!(rules.parent_partial(7,Some("/media/Show")));
        rules.set_path(7,"/other/Show0512/Season",selected);
        assert!(!rules.parent_partial(7,Some("/media/Show")));
        rules.set_parent(8,Some("//server/share/TV"),selected);
        rules.set_path(8,"//SERVER/SHARE/TV/Season",!selected);
        rules.validate().unwrap();
        assert!(rules.parent_partial(8,Some("//server/share/TV")));
        for (id,path) in [(7,Some("/media/Show")),(8,Some("//server/share/TV")),(9,None)]{
            let effective=rules.parent_selected(id,path);
            let differs=|p:&str|rules.path_selected(id,p)!=effective;
            let expected=rules.paths.get(&id).is_some_and(|paths|paths.keys().any(|p|differs(p)))||
                (!rules.parents.contains_key(&id)&&path.is_some_and(|folder|differs(folder)||
                    rules.roots.keys().any(|p|path_within(p,folder).unwrap_or(false)&&differs(p))));
            assert_eq!(rules.parent_partial(id,path),expected);
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_path_override_short_circuit_preserves_inheritance_and_precedence(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        for n in 0..256{
            rules.set_root(&format!("/media/Show{n:04}"),selected,&[]);
        }
        rules.set_path(7,"/media/Show0001",!selected);
        rules.set_path(7,"/media/Show0001/Season",selected);
        rules.set_parent(8,None,!selected);
        rules.set_path(8,"/media/Show0001/Season",selected);
        for id in [7,8,9]{
            for path in ["/media/Show0001/file.mkv","/media/Show0001/Season/file.mkv",
                "/media/Show0002/file.mkv","/media/show0001/file.mkv","/outside/file.mkv",
                "relative/invalid","//server/share/TV/file.mkv"]{
                let parent=rules.parent_selected(id,Some(path));
                let expected=rules.paths.get(&id).map(|paths|
                    HierarchyRules::nearest(paths,path,parent)).unwrap_or(parent);
                assert_eq!(rules.path_selected(id,path),expected,"{id}: {path}");
            }
        }
        assert_eq!(rules.path_selected(7,"/media/Show0001/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/Show0001/Season/file.mkv"),selected);
        assert_eq!(rules.path_selected(9,"/media/Show0001/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_nearest_matches_reference_across_large_mixed_rule_sets(){
    for selected in [true,false]{
        let mut rules=std::collections::BTreeMap::new();
        for n in 0..1024{
            rules.insert(format!("/media/Show{n:04}"),selected);
            rules.insert(format!("/media/Show{n:04}/Season"),!selected);
        }
        rules.insert("/".into(),!selected);
        rules.insert("/media".into(),selected);
        rules.insert("/media/show0001".into(),!selected);
        rules.insert(r"\\server\share\TV".into(),selected);
        rules.insert("//SERVER/SHARE/tv/Season".into(),!selected);
        rules.insert("//server/share/TV2".into(),selected);
        rules.insert("C:/Media".into(),selected);
        rules.insert("c:/media/Show".into(),!selected);
        rules.insert("relative/invalid".into(),selected);
        for path in ["/media/Show0001/Season/file.mkv","/media/Show0001/Other/file.mkv",
            "/media/show0001/file.mkv","/media/Show1024/file.mkv","/outside/file.mkv",
            "//server/share/TV/Season/file.mkv","//SERVER/SHARE/TV/Other/file.mkv",
            "//server/share/TV2/file.mkv","//server/share/TV3/file.mkv",
            "C:/MEDIA/SHOW/file.mkv","c:/media/Other/file.mkv","D:/media/file.mkv",
            "relative/invalid","/"]{
            let expected=rules.iter().filter(|(p,_)|path_within(path,p).unwrap_or(false))
                .max_by_key(|(p,_)|remote(p).map(|(_,parts,_)|parts.len()).unwrap_or(0))
                .map(|(_,v)|*v).unwrap_or(!selected);
            assert_eq!(HierarchyRules::nearest(&rules,path,!selected),expected,"{path}");
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_preserves_large_disjoint_owner_membership(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        for id in 1..=512{
            let folder=format!("/media/Show{id:04}");
            rules.set_parent(id,Some(&folder),selected);
            rules.set_path(id,&format!("{folder}/Season"),!selected);
            rules.set_path(id,&format!("/other/Show{id:04}"),selected);
        }
        rules.set_parent(513,Some(r"\\server\share\TV"),selected);
        rules.set_path(513,"//server/share/TV/Season",!selected);
        rules.set_parent(514,Some("//server/share/TV2"),selected);
        rules.set_root("/media/Show0001",!selected,&[]);
        assert_eq!(rules.path_selected(1,"/media/Show0001/New/file.mkv"),!selected);
        assert_eq!(rules.path_selected(1,"/other/Show0001/file.mkv"),selected);
        for id in 2..=512{
            assert_eq!(rules.path_selected(id,&format!("/media/Show{id:04}/New/file.mkv")),selected);
            assert_eq!(rules.path_selected(id,&format!("/media/Show{id:04}/Season/file.mkv")),!selected);
        }
        rules.set_root("//SERVER/SHARE/tv/Season",selected,&[]);
        assert_eq!(rules.path_selected(513,"//server/share/TV/Season/file.mkv"),selected);
        assert_eq!(rules.path_selected(514,"//server/share/TV2/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_redundant_root_resets_reuse_covering_owner_membership(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        rules.set_path(7,"/media/TV2/Show",selected);
        for n in 0..128{
            rules.set_root(&format!("/media/TV/Show/Season{n}"),selected,&[]);
        }
        assert_eq!(rules.paths.get(&7).unwrap().len(),2);
        rules.set_root("/media/TV/Show/Season1",!selected,&[]);
        assert_eq!(rules.paths.get(&7).unwrap().len(),3);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season1/file.mkv"),!selected);
        rules.set_root("/media/TV/Show/Season1",selected,&[]);
        assert_eq!(rules.paths.get(&7).unwrap().len(),2);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV/Show/Season1",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season1/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season2/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Show/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_redundant_nested_choices_reuse_covering_membership(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        for n in 0..128{
            rules.set_path(7,&format!("/media/TV/Show/Season{n}"),selected);
        }
        assert_eq!(rules.paths.get(&7).unwrap().len(),1);
        rules.set_path(7,"/media/TV/Show/Season1",!selected);
        assert_eq!(rules.paths.get(&7).unwrap().len(),2);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season1/file.mkv"),!selected);
        rules.set_path(7,"/media/TV/Show/Season1",selected);
        assert_eq!(rules.paths.get(&7).unwrap().len(),1);
        rules.set_path(7,"/media/TV2/Show",selected);
        assert_eq!(rules.paths.get(&7).unwrap().len(),2);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV/Show/Season1",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season1/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season2/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Show/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_owner_reset_compaction_indexes_large_disjoint_and_unc_paths(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        let mut known=std::collections::BTreeMap::new();
        for n in 0..2048{
            known.insert(format!("/media/Show{n:04}"),!selected);
            known.insert(format!("/media/Show{n:04}/Season"),selected);
        }
        known.insert(r"\\server\share\TV".into(),!selected);
        known.insert("//SERVER/SHARE/tv/Show".into(),selected);
        known.insert("//server/share/TV2/Show".into(),!selected);
        known.insert("/media/show0000".into(),!selected);
        rules.paths.insert(7,known);
        rules.set_parent(7,None,selected);
        let known=rules.paths.get(&7).unwrap();
        assert_eq!(known.len(),2051);
        assert!(known.values().all(|v|*v==selected));
        assert!(known.contains_key("/media/show0000"));
        assert!(known.contains_key("/media/Show0000"));
        assert!(known.contains_key("//server/share/TV2/Show"));
        rules.validate().unwrap();
        rules.set_root("//server/share/TV/Show",!selected,&[]);
        assert_eq!(rules.path_selected(7,"//SERVER/SHARE/TV/Show/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"//server/share/TV2/Show/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_owner_reset_compacts_redundant_membership_without_losing_siblings(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/TV/Show"),!selected);
        rules.set_path(7,"/media/TV/Show/Season1",selected);
        rules.set_path(7,"/media/TV/Show/Season2",selected);
        rules.set_path(7,"/media/TV2/Show",selected);
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        let known=rules.paths.get(&7).unwrap();
        assert_eq!(known.len(),2);
        assert_eq!(known.get("/media/TV/Show"),Some(&selected));
        assert_eq!(known.get("/media/TV2/Show"),Some(&selected));
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV/Show/Season1",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season1/new.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season2/new.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Show/new.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_mixed_state_respects_masked_listed_owner_policy(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,Some("/media/TV/Show"),!selected);
        assert!(rules.root_has_listed_owner_exception(7,"/media/TV/Show","/media/TV"));
        rules.set_root("/media/TV",selected,&[]);
        assert!(!rules.root_has_listed_owner_exception(7,"/media/TV/Show","/media/TV"));
        assert!(!rules.root_has_path_exceptions("/media/TV"));
        assert_eq!(rules.parent_selected(7,Some("/media/TV/Show")),!selected);
        assert_eq!(rules.path_selected(7,"/outside/file.mkv"),!selected);
        rules.set_parent(8,Some("/media/TV2/Show"),!selected);
        assert!(!rules.root_has_listed_owner_exception(8,"/media/TV2/Show","/media/TV"));
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let restored:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        assert!(!restored.root_has_listed_owner_exception(7,"/media/TV/Show","/media/TV"));
    }
}
#[cfg(test)]
#[test]
fn hierarchy_parent_mixed_state_uses_effective_inherited_rules(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_root("/media/TV/Show/Season",!selected,&[]);
        assert!(rules.parent_partial(7,Some("/media/TV/Show")));
        assert!(!rules.parent_partial(8,Some("/media/Other")));
        rules.set_path(7,"/media/TV/Show/Season",selected);
        assert!(!rules.parent_partial(7,Some("/media/TV/Show")));
        assert!(rules.parent_partial(8,Some("/media/TV/Show")));
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        assert!(!rules.parent_partial(7,Some("/media/TV/Show")));
        rules.set_path(7,"/media/TV/Show/Season",!selected);
        assert!(rules.parent_partial(7,Some("/media/TV/Show")));
        assert!(rules.parent_partial(7,None));
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        assert!(!rules.parent_partial(7,Some("/media/TV/Show")));
        let bytes=serde_json::to_vec(&rules).unwrap();
        let restored:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        assert!(!restored.parent_partial(7,Some("/media/TV/Show")));
        assert!(restored.parent_partial(8,Some("/media/TV/Show")));
    }
}
#[cfg(test)]
#[test]
fn hierarchy_parent_reset_retains_known_membership_without_old_exceptions(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,Some("/media/TV/Show"),!selected);
        rules.set_path(7,"/media/Music/Keep",selected);
        rules.set_path(7,"/media/TV/Show/Season",selected);
        rules.set_parent(7,Some("/media/TV/Show"),selected);
        rules.set_parent(8,None,selected);
        assert!(rules.paths.get(&7).unwrap().values().all(|v|*v==selected));
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Season/file.mkv"),selected);
        assert!(!rules.path_partial(7,"/media/TV/Show"));
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/Music/Keep/file.mp3"),selected);
        assert_eq!(rules.path_selected(8,"/media/TV/file.mkv"),selected);
        rules.set_root("/media/Music",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/Music/Unloaded/file.mp3"),!selected);
        assert_eq!(rules.path_selected(7,"/outside/file.mkv"),selected);
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_first_redundant_path_choice_respects_posix_identity(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        rules.set_parent(8,None,selected);
        rules.set_path(7,"/media/TV/Show",selected);
        rules.set_path(7,"/media/tv/Show",selected);
        rules.set_path(7,"/media/TV2/Show",selected);
        rules.set_root("/media/TV",!selected,&[]);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/tv/Show/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Show/file.mkv"),selected);
        assert_eq!(rules.path_selected(8,"/media/TV/Show/file.mkv"),selected);
        rules.set_root("/media/tv",!selected,&[]);
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/tv/Unloaded/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Show/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_first_redundant_path_choice_establishes_owner_association(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        rules.set_parent(8,None,selected);
        rules.set_path(7,"/media/TV/Show",selected);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/file.mkv"),selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Unloaded/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/Music/file.mp3"),selected);
        assert_eq!(rules.path_selected(8,"/media/TV/file.mkv"),selected);
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/Unloaded/file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_redundant_path_choice_preserves_unc_identity_and_siblings(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        rules.set_path(7,r"\\server\share\TV\Show",!selected);
        rules.set_path(7,r"\\server\share\TV2\Keep",!selected);
        rules.set_path(7,r"\\server\other\TV\Keep",!selected);
        rules.set_root(r"//SERVER/SHARE/tv",selected,&[]);
        rules.set_path(7,r"\\server\share\TV",selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root(r"//server/share/TV",!selected,&[]);
        assert_eq!(rules.path_selected(7,r"\\server\share\TV\Unloaded\file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,r"\\server\share\TV2\file.mkv"),selected);
        assert_eq!(rules.path_selected(7,r"\\server\share\TV2\Keep\file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,r"\\server\other\TV\Keep\file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,r"\\server\other\TV\file.mkv"),selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_preserves_owner_association_after_redundant_path_choice(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        rules.set_path(7,"/media/TV/Show",!selected);
        rules.set_path(7,"/media/Music/Keep",!selected);
        rules.set_root("/media/TV",selected,&[]);
        rules.set_path(7,"/media/TV",selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut rules:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        rules.set_root("/media/TV",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/Music/file.mp3"),selected);
        assert_eq!(rules.path_selected(7,"/media/Music/Keep/file.mp3"),!selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_relisted_owner_removes_stale_owner_policy(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,!selected);
        rules.set_path(7,"/media/TV/Show",selected);
        rules.set_path(7,"/media/Music/Keep",selected);
        rules.set_root("/media/TV",selected,&[]);
        assert!(rules.parents.contains_key(&7));
        rules.set_root("/media/TV",!selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),!selected);
        rules.set_root("/media/TV",selected,&[7]);
        assert!(!rules.parents.contains_key(&7));
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/Music/Keep/file.mp3"),selected);
        assert_eq!(rules.path_selected(7,"/media/Music/Other/file.mp3"),!selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        let mut restored:HierarchyRules=serde_json::from_slice(&bytes).unwrap();
        restored.set_root("/media/TV",!selected,&[7]);
        assert_eq!(restored.path_selected(7,"/media/TV/Unloaded/file.mkv"),!selected);
        assert_eq!(restored.path_selected(7,"/media/Music/Keep/file.mp3"),selected);
        restored.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_retains_multiple_unlisted_owners_after_roundtrip(){
    for default in [true,false]{
        let mut rules=HierarchyRules::new(default);
        rules.set_parent(7,None,false);
        rules.set_parent(8,None,true);
        rules.set_parent(9,None,false);
        rules.set_path(7,"/media/TV/Show",true);
        rules.set_path(8,"/media/TV/Other",false);
        rules.set_path(9,"/media/TV2/Keep",true);
        for selected in [true,false,true,false]{
            rules.set_root("/media/TV",selected,&[]);
            rules.validate().unwrap();
            let bytes=serde_json::to_vec(&rules).unwrap();
            rules=serde_json::from_slice::<HierarchyRules>(&bytes).unwrap();
            for id in [7,8]{
                assert_eq!(rules.path_selected(id,"/media/TV/Unloaded/file.mkv"),selected);
            }
            assert!(!rules.path_selected(7,"/media/Music/file.mp3"));
            assert!(rules.path_selected(8,"/media/Music/file.mp3"));
            assert!(!rules.path_selected(9,"/media/TV/file.mkv"));
            assert!(rules.path_selected(9,"/media/TV2/Keep/file.mkv"));
            assert!(!rules.root_has_path_exceptions("/media/TV"));
        }
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_repeated_opposite_choices_preserve_outside_policy(){
    let mut rules=HierarchyRules::new(true);
    rules.set_parent(7,None,false);
    rules.set_path(7,"/media/TV/Show",true);
    rules.set_path(7,"/media/Music/Keep",true);
    for selected in [true,false,true,false,true]{
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/Show/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV/Unloaded/file.mkv"),selected);
        assert!(rules.path_selected(7,"/media/Music/Keep/file.mp3"));
        assert!(!rules.path_selected(7,"/media/Music/Other/file.mp3"));
        assert!(!rules.root_has_path_exceptions("/media/TV"));
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_respects_posix_case_and_component_boundaries(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,None,!selected);
        rules.set_path(7,"/media/TV/Show",selected);
        rules.set_path(7,"/media/tv/Keep",selected);
        rules.set_path(7,"/media/TV2/Keep",selected);
        rules.set_root("/media/TV",selected,&[]);
        assert_eq!(rules.path_selected(7,"/media/TV/New/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/tv/Keep/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/tv/Other/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Keep/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"/media/TV2/Other/file.mkv"),!selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        assert_eq!(serde_json::from_slice::<HierarchyRules>(&bytes).unwrap(),rules);
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_respects_unc_component_boundaries(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,None,!selected);
        rules.set_path(7,"//server/share/TV/Show",selected);
        rules.set_path(7,"//server/share/TV2/Keep",selected);
        rules.set_root("//SERVER/SHARE/tv",selected,&[]);
        assert_eq!(rules.path_selected(7,"//server/share/TV/New/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"//server/share/TV2/Keep/file.mkv"),selected);
        assert_eq!(rules.path_selected(7,"//server/share/TV2/Other/file.mkv"),!selected);
        assert_eq!(rules.path_selected(7,"//server/other/TV/file.mkv"),!selected);
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_overrides_unlisted_owner_with_proven_descendant(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_parent(7,None,!selected);
        rules.set_path(7,r"D:\Media\TV\Show",selected);
        rules.set_parent(8,None,!selected);
        rules.set_path(8,r"D:\Other\Keep",selected);
        rules.set_root("d:/media/tv",selected,&[]);
        assert_eq!(rules.parents.get(&7),Some(&!selected));
        assert_eq!(rules.path_selected(7,r"D:\Media\TV\Unloaded\new.mkv"),selected);
        assert_eq!(rules.path_selected(7,r"D:\Media\Music\keep.mp3"),!selected);
        assert_eq!(rules.path_selected(8,r"D:\Media\TV\new.mkv"),!selected);
        assert_eq!(rules.path_selected(8,r"D:\Other\Keep\new.mkv"),selected);
        assert!(!rules.root_has_path_exceptions("d:/media/tv"));
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        assert_eq!(serde_json::from_slice::<HierarchyRules>(&bytes).unwrap(),rules);
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_reset_overrides_covering_path_without_changing_siblings(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(selected);
        rules.set_path(7,r"D:\Media",!selected);
        rules.set_path(8,r"D:\Other",!selected);
        assert!(rules.root_has_path_exceptions("d:/media/tv"));
        rules.set_root("d:/media/tv",selected,&[]);
        assert_eq!(rules.path_selected(7,r"D:\Media\TV\unloaded.mkv"),selected);
        assert_eq!(rules.path_selected(7,r"D:\Media\Music\keep.mp3"),!selected);
        assert_eq!(rules.path_selected(8,r"D:\Other\keep.mkv"),!selected);
        assert!(!rules.root_has_path_exceptions("d:/media/tv"));
        rules.validate().unwrap();
    }
}
#[cfg(test)]
#[test]
fn hierarchy_root_mixed_state_uses_effective_values_and_covering_ancestors(){
    let mut rules=HierarchyRules::new(true);
    rules.set_parent(7,None,false);
    rules.set_path(7,"/tv/show",true);
    assert!(!rules.root_has_path_exceptions("/tv"));
    rules.set_path(8,"/tv",false);
    assert!(rules.root_has_path_exceptions("/tv/show"));
    assert!(!rules.root_has_path_exceptions("/music"));
    rules.set_path(8,"/tv/show",true);
    assert!(!rules.root_has_path_exceptions("/tv/show"));
    assert!(rules.root_has_path_exceptions("/tv"));
}
#[cfg(test)]
#[test]
fn hierarchy_root_reports_unlisted_path_exceptions_without_unrelated_roots(){
    let mut rules=HierarchyRules::new(true);
    rules.set_path(7,r"D:\TV\Unloaded",false);
    rules.set_path(8,r"D:\Other\Keep",false);
    assert!(rules.root_has_path_exceptions("d:/tv"));
    assert!(rules.root_has_path_exceptions("d:/other"));
    assert!(!rules.root_has_path_exceptions("d:/tv2"));
    rules.set_root("d:/tv",true,&[]);
    assert!(!rules.root_has_path_exceptions("d:/tv"));
    assert!(rules.root_has_path_exceptions("d:/other"));
}
#[cfg(test)]
#[test]
fn hierarchy_root_clears_unlisted_owner_path_exceptions_only_within_root(){
    for selected in [true,false]{
        let mut rules=HierarchyRules::new(!selected);
        rules.set_parent(7,None,selected);
        rules.set_path(7,r"D:\TV\Show\Season",!selected);
        rules.set_path(7,r"D:\Other\Keep",!selected);
        rules.set_path(8,r"D:\TV\Unloaded",selected);
        rules.set_root(r"d:/tv",selected,&[]);
        assert_eq!(rules.parents.get(&7),Some(&selected));
        assert_eq!(rules.path_selected(7,r"D:\TV\Show\Season\new.mkv"),selected);
        assert_eq!(rules.path_selected(7,r"D:\Other\Keep\new.mkv"),!selected);
        assert!(!rules.paths.contains_key(&8));
        assert_eq!(rules.path_selected(8,r"D:\TV\Unloaded\new.mkv"),selected);
        assert_eq!(rules.path_selected(8,r"D:\Other\new.mkv"),!selected);
        rules.validate().unwrap();
        let bytes=serde_json::to_vec(&rules).unwrap();
        assert_eq!(serde_json::from_slice::<HierarchyRules>(&bytes).unwrap(),rules);
    }
}
#[cfg(test)]
#[test]
fn hierarchy_select_mixed_folder_overrides_unloaded_inherited_root_descendants(){
    let mut rules=HierarchyRules::new(true);
    rules.set_root("/tv/show/season2",false,&[]);
    assert!(rules.path_selected(7,"/tv/show"));
    assert!(rules.path_partial(7,"/tv/show"));
    rules.set_path(7,"/tv/show",true);
    assert!(!rules.path_partial(7,"/tv/show"));
    assert!(rules.path_selected(7,"/tv/show/season2/new/unloaded.mkv"));
    assert!(!rules.path_selected(8,"/tv/show/season2/new/unloaded.mkv"));
    let mut inverse=HierarchyRules::new(false);
    inverse.set_root("/tv/show/season2",true,&[]);
    assert!(!inverse.path_selected(7,"/tv/show"));
    assert!(inverse.path_partial(7,"/tv/show"));
    inverse.set_path(7,"/tv/show",false);
    assert!(!inverse.path_partial(7,"/tv/show"));
    assert!(!inverse.path_selected(7,"/tv/show/season2/new/unloaded.mkv"));
    assert!(inverse.path_selected(8,"/tv/show/season2/new/unloaded.mkv"));
    for policy in [rules,inverse]{
        policy.validate().unwrap();
        let bytes=serde_json::to_vec(&policy).unwrap();
        assert_eq!(serde_json::from_slice::<HierarchyRules>(&bytes).unwrap(),policy);
    }
}
#[cfg(test)]
#[test]
fn hierarchy_mixed_state_ignores_masked_root_rules_but_retains_deeper_exclusions(){
    let mut rules=HierarchyRules::new(false);
    rules.set_root("/tv",true,&[]);
    rules.set_root("/tv/show/season2",false,&[]);
    // Root exclusion is effective for other owners, but this owner's
    // explicit subtree policy masks it. Do not present a false mixed state.
    rules.set_path(7,"/tv/show/season2",true);
    assert!(rules.path_selected(7,"/tv/show/season2/unloaded.mkv"));
    assert!(!rules.path_partial(7,"/tv/show"));
    assert!(rules.path_partial(8,"/tv/show"));
    assert!(!rules.path_selected(8,"/tv/show/season2/unloaded.mkv"));
    rules.set_path(7,"/tv/show/season2/special",false);
    assert!(rules.path_partial(7,"/tv/show"));
    assert!(rules.path_partial(7,"/tv/show/season2"));
    assert!(!rules.path_selected(7,"/tv/show/season2/special/unloaded.mkv"));
    rules.set_path(7,"/tv/show/season2/special/keep",true);
    assert!(rules.path_partial(7,"/tv/show/season2/special"));
    assert!(rules.path_selected(7,"/tv/show/season2/special/keep/unloaded.mkv"));
    rules.validate().unwrap();
    let encoded=serde_json::to_vec(&rules).unwrap();
    let reopened:HierarchyRules=serde_json::from_slice(&encoded).unwrap();
    assert_eq!(reopened,rules);
    assert!(reopened.path_partial(7,"/tv/show"));
    assert!(reopened.path_partial(8,"/tv/show"));
}
#[cfg(test)]
#[test]
fn hierarchy_inherits_unloaded_descendants_and_isolates_parent_ownership(){
    let mut rules=HierarchyRules::new(true);
    rules.set_parent(7,Some("/music/artist"),false);
    assert!(!rules.path_selected(7,"/music/artist/new/unseen.mp3"));
    assert!(rules.path_selected(8,"/music/artist/new/unseen.mp3"));
    rules.set_path(7,"/music/artist/album",true);
    assert!(rules.path_selected(7,"/music/artist/album/new.mp3"));
    assert!(!rules.path_selected(7,"/music/artist/other/new.mp3"));
    rules.set_path(7,"/music/artist/album/skip.mp3",false);
    assert!(rules.path_partial(7,"/music/artist/album"));
    assert!(!rules.path_selected(7,"/music/artist/album/skip.mp3"));
    rules.set_parent(7,Some("/music/artist"),true);
    assert!(rules.path_selected(7,"/outside/new.mp3"));
    assert!(rules.paths.get(&7).unwrap().values().all(|v|*v));
    assert!(!rules.path_partial(7,"/music/artist"));
    assert!(rules.path_selected(7,"/music/artist/album/skip.mp3"));
    rules.set_root("/music",false,&[7,8]);
    assert!(!rules.path_selected(7,"/music/unknown/new.mp3"));
    assert!(rules.path_selected(9,"/other/new.mp3"));
    rules.validate().unwrap();
    let encoded=serde_json::to_vec(&rules.scope()).unwrap();
    assert_eq!(serde_json::from_slice::<Scope>(&encoded).unwrap(),rules.scope());
    assert!(HierarchyRules::new(false).validate().is_err());
    assert_eq!(HierarchyRules::new(true).scope(),Scope::All);
}

#[cfg(test)]
#[test]
fn provider_group_selection_is_explicit_and_protects_observed_connections(){
    use std::collections::BTreeSet;
    let c=ConnectionSettings{instance:"music".into(),service:Service::Lidarr,base_url:"http://example.invalid".into(),mappings:vec![],scope:Scope::Selected{roots:vec![],parent_ids:vec![7]}};
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    let tv=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),mappings:vec![],scope:Scope::All};
    registry.upsert(RegisteredService::from_connection(&tv),false).unwrap();
    let selected=BTreeSet::from(["music".to_owned()]);
    let none=BTreeSet::new();
    let (kept,_)=reconcile_services(&[c.clone()],&[],&registry,&selected,&none,&none).unwrap();
    assert_eq!(kept,vec![c.clone()]); // newly configured TV is not implicitly selected
    let (expanded,_)=reconcile_services(&[c.clone()],&[],&registry,&selected,&selected,&none).unwrap();
    assert_eq!(expanded[0].scope,Scope::All);
    assert!(reconcile_services(&[c.clone()],&[],&registry,&none,&none,&selected).is_err());
    assert!(reconcile_services(&[c],&[],&registry,&none,&none,&none).unwrap().0.is_empty());
    let both=BTreeSet::from(["music".to_owned(),"tv".to_owned()]);
    assert_eq!(reconcile_services(&[],&[],&registry,&both,&both,&none).unwrap().0.len(),2);
}

#[cfg(test)]
#[test]
fn mapping_repair_preserves_scope_trust_observations_and_exact_registry_identity(){
    use crate::media_inventory as inv;
    let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
    let old_root=root.join("old");let new_root=root.join("new");
    std::fs::create_dir(&old_root).unwrap();std::fs::create_dir(&new_root).unwrap();
    let old=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://example.invalid".into(),scope:Scope::Selected{roots:vec![],parent_ids:vec![7]},mappings:vec![Mapping{remote_root:"/tv".into(),local_root:old_root}]};
    let project=root.join("repair.json.das");
    let mut p=crate::project::Project::default();p.media_connections=vec![old.clone()];p.media_http_trust=vec![HttpTrust::for_connection(&old)];
    crate::project::create_managed(&project,&p).unwrap();
    let (mut expected,rev)=crate::project::load_revision(&project).unwrap();
    let attempt=inv::begin(&project,&rev,&old).unwrap();
    inv::finish(&attempt,crate::media_api::Review{version:crate::media_api::Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![]}).unwrap();
    let old_observation=inv::load(&project,&rev,&old).unwrap().snapshot_id;
    let db=inv::database_path(&project).unwrap();let evidence=std::fs::read(&db).unwrap();
    let prior=std::fs::read(&project).unwrap();
    let mut repaired=old.clone();repaired.mappings[0].local_root=new_root;
    let entry=RegisteredService::from_connection(&repaired);
    let mut registry=ServiceRegistry::default();registry.upsert(entry.clone(),false).unwrap();
    assert!(adopt_project_mappings(&project,&rev,&root,&old,&entry).is_err());
    ServiceRegistry::save(&root,&ServiceRegistry::default(),&registry).unwrap();
    let mut wrong=repaired.clone();wrong.base_url="https://other.invalid".into();
    assert!(mapping_update(&old,&RegisteredService::from_connection(&wrong)).is_err());
    assert!(adopt_project_mappings(&project,"stale",&root,&old,&entry).is_err());
    assert_eq!(prior,std::fs::read(&project).unwrap());
    let next=adopt_project_mappings(&project,&rev,&root,&old,&entry).unwrap();
    expected.media_connections[0]=repaired.clone();
    let (actual,revision)=crate::project::load_revision(&project).unwrap();
    assert_eq!(next,revision);assert_ne!(next,rev);
    assert_eq!(serde_json::to_value(&expected).unwrap(),serde_json::to_value(&actual).unwrap());
    assert_eq!(evidence,std::fs::read(&db).unwrap());
    let view=inv::load(&project,&next,&repaired).unwrap();
    assert!(view.stale&&view.identity_changed);assert!(view.snapshot.is_none());
    assert!(inv::has_instance_history(&project,"tv").unwrap());assert!(old_observation.is_some());
    assert!(adopt_project_mappings(&project,&rev,&root,&old,&entry).is_err());
}

#[cfg(test)]
#[test]
fn unused_endpoint_replacement_is_explicit_and_preserves_history_identity(){
    use crate::media_inventory as inv;
    let t=tempfile::tempdir().unwrap();let root=t.path().canonicalize().unwrap();
    let old=ConnectionSettings{instance:"tv".into(),service:Service::Sonarr,base_url:"http://old.invalid".into(),scope:Scope::Selected{roots:vec![],parent_ids:vec![7]},mappings:vec![]};
    let mut replacement=old.clone();replacement.base_url="http://new.invalid".into();replacement.scope=Scope::All;
    let mut entry=RegisteredService::from_connection(&replacement);
    assert!(endpoint_replacement(&old,&entry).is_err());
    entry.http_trust=Some(HttpTrust::for_connection(&replacement));
    let mut registry=ServiceRegistry::default();registry.upsert(entry.clone(),false).unwrap();
    ServiceRegistry::save(&root,&ServiceRegistry::default(),&registry).unwrap();
    let mut p=crate::project::Project::default();p.media_connections=vec![old.clone()];p.media_http_trust=vec![HttpTrust::for_connection(&old)];
    let project=root.join("fresh.json.das");crate::project::create_managed(&project,&p).unwrap();
    let (mut expected,rev)=crate::project::load_revision(&project).unwrap();let before=std::fs::read(&project).unwrap();
    assert!(adopt_unused_endpoint(&project,"stale",&root,&old,&entry).is_err());
    let mut wrong=entry.clone();wrong.profile.service=Service::Radarr;wrong.http_trust=None;
    assert!(endpoint_replacement(&old,&wrong).is_err());
    assert_eq!(before,std::fs::read(&project).unwrap());
    let next=adopt_unused_endpoint(&project,&rev,&root,&old,&entry).unwrap();
    expected.media_connections=vec![replacement.clone()];expected.media_http_trust=vec![HttpTrust::for_connection(&replacement)];
    let (actual,r)=crate::project::load_revision(&project).unwrap();assert_eq!(next,r);
    assert_eq!(serde_json::to_value(&actual).unwrap(),serde_json::to_value(&expected).unwrap());
    assert!(!inv::has_instance_history(&project,"tv").unwrap());
    assert!(inv::load(&project,&next,&replacement).unwrap().stale);
    let observed=root.join("observed.json.das");crate::project::create_managed(&observed,&p).unwrap();
    let (_,r)=crate::project::load_revision(&observed).unwrap();
    let attempt=inv::begin(&observed,&r,&old).unwrap();
    inv::finish(&attempt,crate::media_api::Review{version:crate::media_api::Version{application:"Sonarr".into(),version:"4.0".into(),api:"v3".into()},files:vec![]}).unwrap();
    let original=std::fs::read(&observed).unwrap();let db=inv::database_path(&observed).unwrap();let evidence=std::fs::read(&db).unwrap();
    assert!(adopt_unused_endpoint(&observed,&r,&root,&old,&entry).is_err());
    assert_eq!(original,std::fs::read(&observed).unwrap());assert_eq!(evidence,std::fs::read(&db).unwrap());
    assert!(inv::load(&observed,&r,&old).unwrap().snapshot_id.is_some());
}
