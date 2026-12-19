//! Windows native credential storage and direct WinHTTP GET transport.
use super::*;
use std::{ffi::c_void,ptr::{null,null_mut}};
type Handle=*mut c_void;
type Bool=i32;
#[repr(C)]
struct CredUiInfo{size:u32,parent:Handle,message:*const u16,caption:*const u16,banner:Handle}
#[link(name="credui")]
extern "system"{
    fn CredUIPromptForCredentialsW(info:*const CredUiInfo,target:*const u16,reserved:*mut c_void,error:u32,
        username:*mut u16,username_len:u32,password:*mut u16,password_len:u32,save:*mut Bool,flags:u32)->u32;
}
#[link(name="winhttp")]
extern "system"{
    fn WinHttpOpen(agent:*const u16,access:u32,proxy:*const u16,bypass:*const u16,flags:u32)->Handle;
    fn WinHttpConnect(session:Handle,server:*const u16,port:u16,reserved:u32)->Handle;
    fn WinHttpOpenRequest(connection:Handle,verb:*const u16,object:*const u16,version:*const u16,referer:*const u16,accept:*const *const u16,flags:u32)->Handle;
    fn WinHttpSetTimeouts(h:Handle,resolve:i32,connect:i32,send:i32,receive:i32)->Bool;
    fn WinHttpSetOption(h:Handle,option:u32,buffer:*const c_void,len:u32)->Bool;
    fn WinHttpSendRequest(h:Handle,headers:*const u16,header_len:u32,optional:*mut c_void,optional_len:u32,total:u32,context:usize)->Bool;
    fn WinHttpReceiveResponse(h:Handle,reserved:*mut c_void)->Bool;
    fn WinHttpQueryHeaders(h:Handle,level:u32,name:*const u16,buffer:*mut c_void,len:*mut u32,index:*mut u32)->Bool;
    fn WinHttpReadData(h:Handle,buffer:*mut c_void,len:u32,read:*mut u32)->Bool;
    fn WinHttpCloseHandle(h:Handle)->Bool;
    #[cfg(test)]
    fn WinHttpWriteData(h:Handle,buffer:*const c_void,len:u32,written:*mut u32)->Bool;
    fn WinHttpAddRequestHeaders(h:Handle,headers:*const u16,len:u32,modifiers:u32)->Bool;
    fn WinHttpSetStatusCallback(h:Handle,callback:Option<unsafe extern "system" fn(Handle,usize,u32,*mut c_void,u32)>,flags:u32,reserved:usize)->usize;
}
fn wide(s:&str)->Vec<u16>{s.encode_utf16().chain(std::iter::once(0)).collect()}
fn target(c:&ConnectionSettings)->Result<Vec<u16>>{
    c.validate()?;
    // Bind credentials to instance AND server URL; edited endpoints cannot
    // inherit a key from an old endpoint, even with the same instance name.
    let mut h=Sha256::new();
    h.update(c.service.label().as_bytes());h.update([0]);h.update(c.instance.to_ascii_lowercase().as_bytes());
    h.update([0]);h.update(c.base_url.trim_end_matches('/').as_bytes());
    Ok(wide(&format!("DiscArchiveStudio/Media/{:x}",h.finalize())))
}
fn success(ok:Bool,msg:&'static str)->Result<()>{if ok==0{bail!("{msg}");}Ok(())}
#[repr(C)]
struct DataBlob{len:u32,data:*mut u8}
#[link(name="crypt32")]
extern "system"{
    fn CryptProtectData(input:*const DataBlob,description:*const u16,entropy:*const DataBlob,reserved:Handle,prompt:Handle,flags:u32,out:*mut DataBlob)->Bool;
    fn CryptUnprotectData(input:*const DataBlob,description:*mut *mut u16,entropy:*const DataBlob,reserved:Handle,prompt:Handle,flags:u32,out:*mut DataBlob)->Bool;
}
#[link(name="kernel32")]
extern "system"{fn LocalFree(p:Handle)->Handle;}
struct OwnedBlob(DataBlob);
impl Drop for OwnedBlob{fn drop(&mut self){unsafe{if !self.0.data.is_null(){for i in 0..self.0.len as usize{std::ptr::write_volatile(self.0.data.add(i),0);}LocalFree(self.0.data.cast());}}}}
fn machine_crypt(c:&ConnectionSettings,bytes:&[u8],protect:bool)->Result<OwnedBlob>{
    if bytes.is_empty()||bytes.len()>65536{bail!("Invalid machine credential length");}
    let identity=target(c)?;
    let entropy=DataBlob{len:(identity.len()*2) as u32,data:identity.as_ptr() as *mut u8};
    let input=DataBlob{len:bytes.len() as u32,data:bytes.as_ptr() as *mut u8};
    let mut out=OwnedBlob(DataBlob{len:0,data:null_mut()});
    let ok=unsafe{if protect{CryptProtectData(&input,null(),&entropy,null_mut(),null_mut(),5,&mut out.0)}else{CryptUnprotectData(&input,null_mut(),&entropy,null_mut(),null_mut(),1,&mut out.0)}};
    success(ok,"Machine credential encryption or decryption failed")?;
    if out.0.data.is_null()||out.0.len==0||out.0.len>65536{bail!("Invalid machine credential response");}Ok(out)
}
pub fn encrypt_machine_key(c:&ConnectionSettings,key:&ApiKey)->Result<Vec<u8>>{
    let blob=machine_crypt(c,&key.0,true)?;
    Ok(unsafe{std::slice::from_raw_parts(blob.0.data,blob.0.len as usize)}.to_vec())
}
pub fn decrypt_machine_key(c:&ConnectionSettings,bytes:&[u8])->Result<ApiKey>{
    let blob=machine_crypt(c,bytes,false)?;
    let bytes=unsafe{std::slice::from_raw_parts(blob.0.data,blob.0.len as usize)};
    ApiKey::new(std::str::from_utf8(bytes).context("Invalid machine credential")?)
}
#[test]
fn native_machine_credential_file_replacement(){
    let root=tempfile::tempdir().unwrap();
    crate::media::machine::provision_at(root.path()).unwrap();
    let path=root.path().join("DiscArchiveStudio").join("fixture.dpapi");
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let first=ApiKey::new("fixture_first_key").unwrap();let second=ApiKey::new("fixture_second_key").unwrap();
    store_key_at(&path,&c,&first).unwrap();assert_eq!(load_key_at(&path,&c).unwrap().0,first.0);
    store_key_at(&path,&c,&second).unwrap();assert_eq!(load_key_at(&path,&c).unwrap().0,second.0);
    let mut wrong=c.clone();wrong.base_url="https://localhost:8990".into();assert!(load_key_at(&path,&wrong).is_err());
    let bytes=std::fs::read(&path).unwrap();assert!(!bytes.windows(second.0.len()).any(|v|v==second.0));
}
// Run explicitly on the disposable Windows CI runner. No account creation
// occurs in normal tests or in the production application.
#[test]
#[ignore = "requires isolated CI account provisioned by Windows workflow"]
fn distinct_windows_account_reads_but_cannot_mutate_machine_credentials(){
    use crate::media::{RegisteredService,ServiceRegistry};
    let base=PathBuf::from(std::env::var_os("DAS_CI_TEST_ROOT").expect("Isolated CI fixture directory required"));
    crate::media::machine::provision_at(&base).unwrap();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    ServiceRegistry::save_impl(&base,&ServiceRegistry::default(),&registry,true).unwrap();
    let path=base.join("DiscArchiveStudio").join(machine_key_name(&c).unwrap());
    let key=ApiKey::new("fixture_distinct_account_key").unwrap();
    let replacement=ApiKey::new("fixture_replacement").unwrap();
    write_endpoint_metadata(&path,&c).unwrap();store_key_at(&path,&c,&key).unwrap();
    let before=std::fs::read(&path).unwrap();
    let review=credential_review_at(&path).unwrap();
    crate::media::machine::with_distinct_test_account(||{
        assert_eq!(ServiceRegistry::load_protected(&base).unwrap(),registry);
        assert_eq!(load_key_at(&path,&c).unwrap().0,key.0);
        assert_eq!(read_endpoint_metadata(&path).unwrap(),c);
        assert!(ServiceRegistry::save_impl(&base,&registry,&ServiceRegistry::default(),true).is_err());
        assert!(store_key_at(&path,&c,&replacement).is_err());
        assert!(write_endpoint_metadata(&path,&c).is_err());
        assert!(delete_key_at(&path).is_err());
        assert!(revoke_reviewed_at(&path,&c,&review).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
    });
    assert_eq!(std::fs::read(&path).unwrap(),before);
    assert_eq!(ServiceRegistry::load_protected(&base).unwrap(),registry);
    revoke_reviewed_at(&path,&c,&review).unwrap();
    assert!(!path.exists());assert!(!endpoint_metadata_path(&path).exists());
}
#[test]
fn native_standard_token_credential_access_and_removal(){
    let root=tempfile::tempdir().unwrap();
    crate::media::machine::provision_at(root.path()).unwrap();
    let path=root.path().join("DiscArchiveStudio").join("fixture.dpapi");
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let key=ApiKey::new("fixture_shared_key").unwrap();
    let replacement=ApiKey::new("fixture_replacement_key").unwrap();
    store_key_at(&path,&c,&key).unwrap();
    let before=std::fs::read(&path).unwrap();
    crate::media::machine::with_standard_token(||{
        assert_eq!(load_key_at(&path,&c).unwrap().0,key.0);
        assert!(store_key_at(&path,&c,&replacement).is_err());
        assert!(delete_key_at(&path).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
    });
    assert_eq!(std::fs::read(&path).unwrap(),before);
    delete_key_at(&path).unwrap();
    assert!(!path.exists());
    assert!(load_key_at(&path,&c).is_err());
    assert!(delete_key_at(&path).is_err());
}
#[test]
fn machine_dpapi_binds_ciphertext_to_endpoint(){
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let key=ApiKey::new("synthetic_fixture_key").unwrap();
    let encrypted=machine_crypt(&c,&key.0,true).unwrap();
    let bytes=unsafe{std::slice::from_raw_parts(encrypted.0.data,encrypted.0.len as usize)};
    assert!(!bytes.windows(key.0.len()).any(|v|v==key.0));
    let decrypted=machine_crypt(&c,bytes,false).unwrap();
    assert_eq!(unsafe{std::slice::from_raw_parts(decrypted.0.data,decrypted.0.len as usize)},key.0);
    let mut wrong=c.clone();wrong.base_url="https://localhost:8990".into();assert!(machine_crypt(&wrong,bytes,false).is_err());
}
fn machine_key_name(c:&ConnectionSettings)->Result<String>{
    let identity=target(c)?;
    let mut hash=Sha256::new();for unit in identity{hash.update(unit.to_le_bytes());}
    Ok(format!("credential-{:x}.dpapi",hash.finalize()))
}
fn machine_key_path(c:&ConnectionSettings)->Result<PathBuf>{
    Ok(crate::media::machine::base()?.join("DiscArchiveStudio").join(machine_key_name(c)?))
}
// Non-secret endpoint identity only. The filename is independently derived
// from this identity; metadata never contains keys, mappings or scope rules.
#[derive(serde::Serialize,serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialEndpoint{
    instance:String,service:Service,base_url:String,
}
impl CredentialEndpoint{
    fn from_connection(c:&ConnectionSettings)->Self{
        Self{instance:c.instance.clone(),service:c.service,base_url:c.base_url.clone()}
    }
    fn connection(self)->ConnectionSettings{
        ConnectionSettings{instance:self.instance,service:self.service,base_url:self.base_url,mappings:vec![],scope:Scope::All}
    }
}
fn endpoint_metadata_path(path:&Path)->PathBuf{path.with_extension("endpoint.json")}
fn write_endpoint_metadata(path:&Path,c:&ConnectionSettings)->Result<()>{
    use std::io::Write;
    crate::media::machine::require_administrator()?;
    let filename=machine_key_name(c)?;
    if path.file_name().and_then(|v|v.to_str())!=Some(filename.as_str()){bail!("Credential identity does not match filename");}
    let meta=endpoint_metadata_path(path);
    match std::fs::symlink_metadata(&meta){
        Ok(_)=>crate::media::machine::verify_path(&meta,false)?,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into()),
    }
    let bytes=serde_json::to_vec(&CredentialEndpoint::from_connection(c))?;
    if bytes.len()>16384{bail!("Credential endpoint metadata exceeds size limit");}
    let mut temp=tempfile::NamedTempFile::new_in(path.parent().context("Missing credential directory")?)?;
    crate::media::machine::protect_new_file(temp.path())?;
    temp.write_all(&bytes)?;temp.as_file().sync_all()?;
    temp.persist(&meta).map_err(|e|e.error)?;
    crate::media::machine::verify_path(&meta,false)
}
fn read_endpoint_metadata(path:&Path)->Result<ConnectionSettings>{
    crate::media::machine::verify_path(path,false)?;
    read_endpoint_sidecar(path)
}
fn read_endpoint_sidecar(path:&Path)->Result<ConnectionSettings>{
    let meta=endpoint_metadata_path(path);
    crate::media::machine::verify_path(&meta,false)?;
    let mut bytes=Vec::new();
    File::open(meta)?.take(16385).read_to_end(&mut bytes)?;
    if bytes.len()>16384{bail!("Credential endpoint metadata exceeds size limit");}
    let c=serde_json::from_slice::<CredentialEndpoint>(&bytes)?.connection();
    let name=machine_key_name(&c)?;
    if path.file_name().and_then(|v|v.to_str())!=Some(name.as_str()){bail!("Credential endpoint metadata does not match filename");}
    Ok(c)
}
/// Remove only validated metadata for a missing credential. The entire
/// operation runs under the shared mutation lock; no ciphertext is removed.
/// A recreated credential, malformed identity, or unsafe ACL fails closed.
pub fn cleanup_interrupted_credential_metadata(c:&ConnectionSettings)->Result<()>{
    cleanup_interrupted_metadata_at(&crate::media::machine::base()?,c)
}
fn cleanup_interrupted_metadata_at(base:&Path,c:&ConnectionSettings)->Result<()>{
    let name=machine_key_name(c)?;
    crate::media::with_machine_registry_lock_at(base,|_|{
        let path=base.join("DiscArchiveStudio").join(&name);
        match std::fs::symlink_metadata(&path){
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
            Err(e)=>return Err(e.into()),
            Ok(_)=>bail!("Credential exists; metadata cleanup refused"),
        }
        let reviewed=read_endpoint_sidecar(&path)?;
        if machine_key_name(&reviewed)?!=name{bail!("Metadata endpoint changed");}
        // Recheck immediately before unlinking; participating writers are
        // excluded throughout. Never follow redirected credential paths.
        match std::fs::symlink_metadata(&path){
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
            Err(e)=>return Err(e.into()),
            Ok(_)=>bail!("Credential reappeared; metadata cleanup refused"),
        }
        std::fs::remove_file(endpoint_metadata_path(&path))?;
        Ok(())
    })
}
#[test]
fn interrupted_metadata_cleanup_preserves_recreated_credentials_and_rejects_unsafe_records(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path();crate::media::machine::provision_at(base).unwrap();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let path=base.join("DiscArchiveStudio").join(machine_key_name(&c).unwrap());
    let meta=endpoint_metadata_path(&path);
    let key=ApiKey::new("fixture_cleanup_key").unwrap();
    write_endpoint_metadata(&path,&c).unwrap();
    let before=std::fs::read(&meta).unwrap();
    crate::media::machine::with_standard_token(||assert!(cleanup_interrupted_metadata_at(base,&c).is_err()));
    crate::media::with_machine_registry_lock_at(base,|_|{
        assert!(cleanup_interrupted_metadata_at(base,&c).is_err());Ok(())
    }).unwrap();
    assert_eq!(std::fs::read(&meta).unwrap(),before);
    store_key_at(&path,&c,&key).unwrap();
    let ciphertext=std::fs::read(&path).unwrap();
    assert!(cleanup_interrupted_metadata_at(base,&c).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),ciphertext);
    assert_eq!(std::fs::read(&meta).unwrap(),before);
    delete_key_at(&path).unwrap(); // Model interrupted two-file revocation.
    let mut wrong=c.clone();wrong.base_url="https://localhost:8990".into();
    std::fs::write(&meta,serde_json::to_vec(&CredentialEndpoint::from_connection(&wrong)).unwrap()).unwrap();
    assert!(cleanup_interrupted_metadata_at(base,&c).is_err());
    assert!(meta.exists());
    write_endpoint_metadata(&path,&c).unwrap();
    cleanup_interrupted_metadata_at(base,&c).unwrap();
    assert!(!meta.exists());assert!(!path.exists());
    assert!(cleanup_interrupted_metadata_at(base,&c).is_err());
}
/// Explicitly identify an existing credential from a reviewed endpoint.
/// No network access, key replacement, or project changes.
pub fn identify_retained_key(c:&ConnectionSettings)->Result<()>{
    identify_retained_key_at(&crate::media::machine::base()?,c)
}
fn identify_retained_key_at(base:&Path,c:&ConnectionSettings)->Result<()>{
    let name=machine_key_name(c)?;
    crate::media::with_machine_registry_lock_at(base,|_|{
        let path=base.join("DiscArchiveStudio").join(&name);
        let _key=load_key_at(&path,c)?;
        write_endpoint_metadata(&path,c)
    })
}
/// A read-only count of protected credential files. Unmatched names do
/// not prove that an endpoint is unused; historical projects may refer to it.
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct CredentialInventory{
    pub registered:usize,
    pub retained:usize,
    pub unverified:usize,
    pub identified_retained:Vec<ConnectionSettings>,
    pub interrupted_metadata:Vec<ConnectionSettings>,
}
pub fn credential_inventory()->Result<CredentialInventory>{
    let base=crate::media::machine::base()?;
    credential_inventory_at(&base,&crate::media::ServiceRegistry::load_machine()?)
}
fn credential_inventory_at(base:&Path,registry:&crate::media::ServiceRegistry)->Result<CredentialInventory>{
    let dir=base.join("DiscArchiveStudio");
    crate::media::machine::verify_path(&dir,true)?;
    let mut known=std::collections::BTreeSet::new();
    for entry in &registry.services{known.insert(machine_key_name(&entry.connection()?)?);}
    let mut report=CredentialInventory{registered:0,retained:0,unverified:0,identified_retained:vec![],interrupted_metadata:vec![]};
    for item in std::fs::read_dir(&dir)?{
        let item=item?;
        let name=item.file_name();
        let Some(name)=name.to_str()else{continue;};
        if let Some(hash)=name.strip_prefix("credential-").and_then(|v|v.strip_suffix(".endpoint.json")){
            if hash.len()==64&&hash.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)){
                let path=dir.join(format!("credential-{hash}.dpapi"));
                if matches!(std::fs::symlink_metadata(&path),Err(e) if e.kind()==std::io::ErrorKind::NotFound){
                    if let Ok(c)=read_endpoint_sidecar(&path){report.interrupted_metadata.push(c);}
                }
            }
            continue;
        }
        let Some(hash)=name.strip_prefix("credential-").and_then(|v|v.strip_suffix(".dpapi"))else{continue;};
        if hash.len()!=64||!hash.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))||crate::media::machine::verify_path(&item.path(),false).is_err(){
            report.unverified+=1;continue;
        }
        if known.contains(name){report.registered+=1;}else{report.retained+=1;if let Ok(c)=read_endpoint_metadata(&item.path()){report.identified_retained.push(c);}}
    }
    report.identified_retained.sort_by(|a,b|(&a.instance,&a.base_url,a.service.label()).cmp(&(&b.instance,&b.base_url,b.service.label())));
    report.interrupted_metadata.sort_by(|a,b|(&a.instance,&a.base_url,a.service.label()).cmp(&(&b.instance,&b.base_url,b.service.label())));
    Ok(report)
}
#[test]
fn machine_credential_inventory_counts_retained_without_deleting_or_decrypting(){
    use crate::media::{RegisteredService,ServiceRegistry};
    let root=tempfile::tempdir().unwrap();
    let base=root.path();
    crate::media::machine::provision_at(base).unwrap();
    let dir=base.join("DiscArchiveStudio");
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let mut old=c.clone();old.base_url="https://localhost:8990".into();
    let key=ApiKey::new("fixture_inventory_key").unwrap();
    let active=dir.join(machine_key_name(&c).unwrap());
    let retained=dir.join(machine_key_name(&old).unwrap());
    store_key_at(&active,&c,&key).unwrap();store_key_at(&retained,&old,&key).unwrap();
    let before=std::fs::read(&retained).unwrap();
    std::fs::write(dir.join("credential-invalid.dpapi"),b"unverified").unwrap();
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    assert_eq!(credential_inventory_at(base,&registry).unwrap(),CredentialInventory{registered:1,retained:1,unverified:1,identified_retained:vec![],interrupted_metadata:vec![]});
    assert_eq!(std::fs::read(&retained).unwrap(),before);
    assert!(active.exists());
}
#[test]
fn protected_endpoint_metadata_identifies_retained_key_without_project(){
    use crate::media::ServiceRegistry;
    let root=tempfile::tempdir().unwrap();
    let base=root.path();crate::media::machine::provision_at(base).unwrap();
    let dir=base.join("DiscArchiveStudio");
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Lidarr,base_url:"https://localhost:8686".into(),mappings:vec![],scope:Scope::All};
    let key=ApiKey::new("fixture_metadata_key").unwrap();
    let path=dir.join(machine_key_name(&c).unwrap());
    store_key_at(&path,&c,&key).unwrap();
    let before=std::fs::read(&path).unwrap();
    let empty=ServiceRegistry::default();
    assert!(credential_inventory_at(base,&empty).unwrap().identified_retained.is_empty());
    crate::media::machine::with_standard_token(||assert!(identify_retained_key_at(base,&c).is_err()));
    identify_retained_key_at(base,&c).unwrap();
    let meta=endpoint_metadata_path(&path);
    crate::media::machine::verify_path(&meta,false).unwrap();
    assert_eq!(credential_inventory_at(base,&empty).unwrap().identified_retained,vec![c.clone()]);
    assert_eq!(std::fs::read(&path).unwrap(),before);
    let data=std::fs::read(&meta).unwrap();
    assert!(!data.windows(key.0.len()).any(|v|v==key.0));
    let mut wrong=c.clone();wrong.base_url="https://localhost:8687".into();
    assert!(identify_retained_key_at(base,&wrong).is_err());
    std::fs::write(&meta,serde_json::to_vec(&CredentialEndpoint::from_connection(&wrong)).unwrap()).unwrap();
    assert!(credential_inventory_at(base,&empty).unwrap().identified_retained.is_empty());
    identify_retained_key_at(base,&c).unwrap();
    let reviewed=read_endpoint_metadata(&path).unwrap();
    let review=credential_review_at(&path).unwrap();
    delete_retained_key_at(base,&reviewed,&review).unwrap();
    assert!(!meta.exists());
    assert!(credential_inventory_at(base,&empty).unwrap().identified_retained.is_empty());
}
#[derive(Clone,PartialEq,Eq)]
pub struct CredentialReview{ name:String, digest:[u8;32] }
fn credential_review_at(path:&Path)->Result<CredentialReview>{
    crate::media::machine::require_administrator()?;
    crate::media::machine::verify_path(path,false)?;
    let name=path.file_name().and_then(|v|v.to_str()).context("Invalid credential filename")?.to_owned();
    let mut bytes=Vec::new();File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    if bytes.is_empty()||bytes.len()>65536{bail!("Invalid credential size");}
    Ok(CredentialReview{name,digest:Sha256::digest(&bytes).into()})
}
pub fn review_credential(c:&ConnectionSettings)->Result<CredentialReview>{
    credential_review_at(&machine_key_path(c)?)
}
fn require_review(path:&Path,review:&CredentialReview)->Result<()>{
    if credential_review_at(path)?!=*review{bail!("Credential changed since review; review again before removal");}
    Ok(())
}
// Validate metadata before deleting either file. A mismatched or unsafe
// sidecar is left untouched and fails closed; a missing sidecar is normal.
fn revoke_reviewed_at(path:&Path,c:&ConnectionSettings,review:&CredentialReview)->Result<()>{
    require_review(path,review)?;
    let _key=load_key_at(path,c)?;
    let meta=endpoint_metadata_path(path);
    let has_meta=match std::fs::symlink_metadata(&meta){
        Ok(_)=>{let _=read_endpoint_metadata(path)?;true},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>false,
        Err(e)=>return Err(e.into()),
    };
    delete_key_at(path)?;
    if has_meta{std::fs::remove_file(&meta).context("Credential removed; protected endpoint metadata cleanup failed")?;}
    Ok(())
}
/// Explicitly revoke a retained key using the endpoint identity from a
/// saved project. Never infer that an unregistered key is unused.
pub fn delete_retained_key(c:&ConnectionSettings,review:&CredentialReview)->Result<()>{
    delete_retained_key_at(&crate::media::machine::base()?,c,review)
}
fn delete_retained_key_at(base:&Path,c:&ConnectionSettings,review:&CredentialReview)->Result<()>{
    let name=machine_key_name(c)?;
    crate::media::with_machine_registry_lock_at(base,|registry|{
        for entry in &registry.services{
            if machine_key_name(&entry.connection()?)?==name{
                bail!("This credential belongs to a registered endpoint; remove it using its Application settings connection");
            }
        }
        let path=base.join("DiscArchiveStudio").join(&name);
        revoke_reviewed_at(&path,c,review)
    })
}
#[test]
fn retained_credential_removal_is_explicit_and_rejects_registered_identity(){
    use crate::media::{RegisteredService,ServiceRegistry};
    let root=tempfile::tempdir().unwrap();
    let base=root.path();
    crate::media::machine::provision_at(base).unwrap();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let key=ApiKey::new("fixture_retained_key").unwrap();
    let path=base.join("DiscArchiveStudio").join(machine_key_name(&c).unwrap());
    store_key_at(&path,&c,&key).unwrap();
    let mut registry=ServiceRegistry::default();
    registry.upsert(RegisteredService::from_connection(&c),false).unwrap();
    ServiceRegistry::save_impl(base,&ServiceRegistry::default(),&registry,true).unwrap();
    let review=credential_review_at(&path).unwrap();
    let mut alias=c.clone();alias.instance="FIXTURE".into();alias.base_url.push('/');
    assert!(delete_retained_key_at(base,&alias,&review).is_err());
    assert_eq!(load_key_at(&path,&c).unwrap().0,key.0);
    ServiceRegistry::save_impl(base,&registry,&ServiceRegistry::default(),true).unwrap();
    crate::media::machine::with_standard_token(||assert!(delete_retained_key_at(base,&c,&review).is_err()));
    assert_eq!(load_key_at(&path,&c).unwrap().0,key.0);
    crate::media::with_machine_registry_lock_at(base,|_|{
        assert!(delete_retained_key_at(base,&c,&review).is_err());Ok(())
    }).unwrap();
    delete_retained_key_at(base,&c,&review).unwrap();
    assert!(!path.exists());
    assert!(delete_retained_key_at(base,&c,&review).is_err());
}
#[test]
fn stale_credential_review_preserves_replacement_and_metadata(){
    let root=tempfile::tempdir().unwrap();
    let base=root.path();crate::media::machine::provision_at(base).unwrap();
    let c=ConnectionSettings{instance:"fixture".into(),service:Service::Sonarr,base_url:"https://localhost:8989".into(),mappings:vec![],scope:Scope::All};
    let path=base.join("DiscArchiveStudio").join(machine_key_name(&c).unwrap());
    let first=ApiKey::new("fixture_first").unwrap();let next=ApiKey::new("fixture_next").unwrap();
    write_endpoint_metadata(&path,&c).unwrap();store_key_at(&path,&c,&first).unwrap();
    let review=credential_review_at(&path).unwrap();
    store_key_at(&path,&c,&next).unwrap();
    let bytes=std::fs::read(&path).unwrap();
    assert!(delete_retained_key_at(base,&c,&review).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),bytes);
    assert!(endpoint_metadata_path(&path).exists());
    let fresh=credential_review_at(&path).unwrap();
    delete_retained_key_at(base,&c,&fresh).unwrap();
    assert!(!path.exists());assert!(!endpoint_metadata_path(&path).exists());
}
pub fn store_key(entry:&crate::media::RegisteredService,key:&ApiKey)->Result<()>{
    let c=entry.connection()?;
    crate::media::with_machine_service_mutation(entry,||{
        let path=machine_key_path(&c)?;
        // Metadata precedes key publication. A metadata-only record after
        // an interrupted write is ignored by inventory (no credential file).
        write_endpoint_metadata(&path,&c)?;
        store_key_at(&path,&c,key)
    })
}
fn store_key_at(path:&Path,c:&ConnectionSettings,key:&ApiKey)->Result<()>{
    use std::io::Write;
    crate::media::machine::require_administrator()?;
    match std::fs::symlink_metadata(&path){
        Ok(_)=>crate::media::machine::verify_path(&path,false)?,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into()),
    }
    let bytes=encrypt_machine_key(c,key)?;
    let mut temp=tempfile::NamedTempFile::new_in(path.parent().context("Missing credential directory")?)?;
    crate::media::machine::protect_new_file(temp.path())?;
    temp.write_all(&bytes)?;temp.as_file().sync_all()?;
    temp.persist(&path).map_err(|e|e.error)?;
    crate::media::machine::verify_path(&path,false)
}
pub fn load_key(c:&ConnectionSettings)->Result<ApiKey>{
    let path=machine_key_path(c)?;load_key_at(&path,c)
}
fn load_key_at(path:&Path,c:&ConnectionSettings)->Result<ApiKey>{
    crate::media::machine::verify_path(&path,false).context("No accessible machine API key; configure in Application settings")?;
    let mut bytes=Vec::new();File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    decrypt_machine_key(c,&bytes)
}
/// The OS password field is deliberately outside egui's text editing,
/// selection, copy and undo history. The dialog itself never persists a key.
/// Return false on cancel without replacing an existing credential.
pub fn prompt_and_store_key(entry:&crate::media::RegisteredService)->Result<bool>{
    crate::media::machine::require_administrator()?;
    let c=&entry.connection()?;
    let _=endpoint(c,true)?;
    let mut prompt_target=target(c)?;prompt_target.pop();
    prompt_target.extend("/Prompt".encode_utf16());prompt_target.push(0);
    let caption=wide("Disc Archive Studio - media API key");
    let message=wide(&format!("Enter the {} API key for {} in the password field. Do not enter your Windows password. OK stores the encrypted key for all Windows users on this machine.",c.service.label(),c.base_url));
    let info=CredUiInfo{size:std::mem::size_of::<CredUiInfo>() as u32,parent:null_mut(),message:message.as_ptr(),caption:caption.as_ptr(),banner:null_mut()};
    let mut user=[0u16;514];let label=wide("Media API key");user[..label.len()].copy_from_slice(&label);
    struct Password([u16;257]);
    impl Drop for Password{fn drop(&mut self){for b in &mut self.0{unsafe{std::ptr::write_volatile(b,0)}}}}
    let mut password=Password([0;257]);let mut save=0;
    // DO_NOT_PERSIST | ALWAYS_SHOW_UI | GENERIC_CREDENTIALS | KEEP_USERNAME
    let result=unsafe{CredUIPromptForCredentialsW(&info,prompt_target.as_ptr(),null_mut(),0,user.as_mut_ptr(),user.len() as u32,
        password.0.as_mut_ptr(),password.0.len() as u32,&mut save,0x2|0x80|0x40000|0x100000)};
    if result==1223{return Ok(false);}
    if result!=0{bail!("Windows credential entry dialog failed");}
    let n=password.0.iter().position(|b|*b==0).context("Invalid API key length")?;
    let mut key=ApiKey(Vec::with_capacity(n));
    for &b in &password.0[..n]{
        if b>127||!(b as u8).is_ascii_alphanumeric()&&b!=45&&b!=95{bail!("Invalid API key format");}
        key.0.push(b as u8);
    }
    if key.0.is_empty(){bail!("Invalid API key format");}
    store_key(entry,&key)?;Ok(true)
}
pub fn delete_key(entry:&crate::media::RegisteredService,review:&CredentialReview)->Result<()>{
    let c=entry.connection()?;
    crate::media::with_machine_service_mutation(entry,||{
        let path=machine_key_path(&c)?;revoke_reviewed_at(&path,&c,review)
    })
}
fn delete_key_at(path:&Path)->Result<()>{
    crate::media::machine::require_administrator()?;
    crate::media::machine::verify_path(path,false)?;
    std::fs::remove_file(path)?;Ok(())
}
struct Internet(Handle);
impl Internet{
    fn new(h:Handle)->Result<Self>{if h.is_null(){bail!("Could not open Windows HTTP handle");}Ok(Self(h))}
}
impl Drop for Internet{fn drop(&mut self){unsafe{WinHttpCloseHandle(self.0);}}}
struct Endpoint{host:String,port:u16,base:String,https:bool}
fn endpoint(c:&ConnectionSettings,allow_http:bool)->Result<Endpoint>{
    c.validate()?;
    let (https,rest)=if let Some(s)=c.base_url.strip_prefix("https://"){(true,s)}else{(false,c.base_url.strip_prefix("http://").context("Invalid scheme")?)};
    if !https&&!allow_http{bail!("HTTP exposes API keys on the network; explicitly authorize this connection or use HTTPS");}
    let (authority,base)=rest.split_once('/').unwrap_or((rest,""));
    let (host,port)=if let Some(a)=authority.strip_prefix('['){
        let (host,tail)=a.split_once(']').context("Invalid IPv6 address")?;
        host.parse::<std::net::Ipv6Addr>().map_err(|_|anyhow::anyhow!("Invalid IPv6 address"))?;
        (host,if tail.is_empty(){None}else{Some(tail.strip_prefix(':').context("Invalid port")?)})
    }else{
        let (host,p)=authority.split_once(':').map_or((authority,None),|(h,p)|(h,Some(p)));
        if host.is_empty()||!host.bytes().all(|b|b.is_ascii_alphanumeric()||b".-".contains(&b)){bail!("Invalid server hostname");}
        (host,p)
    };
    let port=port.map(|p|p.parse::<u16>().ok().filter(|p|*p!=0).context("Invalid server port")).transpose()?.unwrap_or(if https{443}else{80});
    Ok(Endpoint{host:host.into(),port,base:if base.trim_end_matches('/').is_empty(){String::new()}else{format!("/{}",base.trim_end_matches('/'))},https})
}
// One outstanding operation per asynchronous request. All calls (including
// close) originate on the review worker; callbacks only deliver completion
// notifications. Keep context and buffers alive until HANDLE_CLOSING.
const HANDLE_CLOSING:u32=0x800;
const HEADERS_AVAILABLE:u32=0x20000;
const READ_COMPLETE:u32=0x80000;
const REQUEST_ERROR:u32=0x200000;
const SEND_COMPLETE:u32=0x400000;
#[cfg(test)]
const WRITE_COMPLETE:u32=0x100000;
#[cfg(test)]
thread_local!{
    static PENDING_HTTP_STAGES:std::cell::Cell<u32>=const{std::cell::Cell::new(0)};
    static PENDING_HTTP_SIGNAL:std::cell::RefCell<Option<(u32,std::sync::mpsc::Sender<()>)>>=const{std::cell::RefCell::new(None)};
    static HTTP_CLOSE_DRAINED:std::cell::Cell<u32>=const{std::cell::Cell::new(0)};
    static HTTP_TRACE:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
}
#[cfg(test)]
fn trace_http(args:std::fmt::Arguments<'_>){if HTTP_TRACE.with(|v|v.get()){eprintln!("NATIVE_HTTP_TRACE {args}");}}
struct Notice{status:u32,len:u32}
type Notices=std::sync::mpsc::Sender<Notice>;
unsafe extern "system" fn http_notice(_h:Handle,context:usize,status:u32,_info:*mut c_void,len:u32){
    if context==0{return;}
    // The final closing callback is guaranteed not to overlap any other
    // callback for this request. Clone the sender before notifying the
    // owner, so there is no borrowed context left after send.
    let sender=unsafe{(&*(context as *const Notices)).clone()};
    let _=sender.send(Notice{status,len});
}
// A failed native close is exceptional. Do not retry an invalid/recycled
// handle or allow repeated requests to accumulate unresolved allocations.
static ASYNC_CLOSE_FAILED:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
const CLOSE_FAILURE:&str="Native HTTP cleanup could not be confirmed; restart Disc Archive Studio before another media review";
fn check_close_health(health:&std::sync::atomic::AtomicBool)->Result<()>{
    if health.load(std::sync::atomic::Ordering::Acquire){bail!("{CLOSE_FAILURE}");}Ok(())
}
fn check_async_close_health()->Result<()>{check_close_health(&ASYNC_CLOSE_FAILED)}
// A bounded wait is NOT evidence that native access ended. If the final
// notice is absent, the caller must keep the context and buffer alive.
fn confirm_close(closed:bool,notices:&std::sync::mpsc::Receiver<Notice>,health:&std::sync::atomic::AtomicBool,timeout:std::time::Duration)->bool{
    if closed{
        let deadline=std::time::Instant::now()+timeout;
        loop{
            let remaining=deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero(){break;}
            match notices.recv_timeout(remaining){
                Ok(n) if n.status==HANDLE_CLOSING=>return true,
                Ok(_)=>continue,
                Err(_)=>break,
            }
        }
    }
    health.store(true,std::sync::atomic::Ordering::Release);
    false
}
struct AsyncRequest{
    handle:Option<Internet>,
    // Heap storage stays stable when this owner is moved.
    context:Option<Box<Notices>>,
    notices:std::sync::mpsc::Receiver<Notice>,
    chunk:Box<[u8;8192]>,
}
impl AsyncRequest{
    fn new(handle:Internet)->Result<Self>{
        check_async_close_health()?;
        let (tx,rx)=std::sync::mpsc::channel();
        let context=Box::new(tx);
        let value=(&*context as *const Notices) as usize;
        // Set a nonzero context before installing the callback; failure
        // during setup needs no callback drain because none was installed.
        success(unsafe{WinHttpSetOption(handle.0,45,(&value as *const usize).cast(),std::mem::size_of::<usize>() as u32)},"Could not bind HTTP request context")?;
        let flags=0x400|HANDLE_CLOSING|HEADERS_AVAILABLE|READ_COMPLETE|REQUEST_ERROR|SEND_COMPLETE;
        #[cfg(test)]
        let flags=flags|WRITE_COMPLETE;
        let previous=unsafe{WinHttpSetStatusCallback(handle.0,Some(http_notice),flags,0)};
        if previous==usize::MAX{bail!("Could not register HTTP completion callback");}
        Ok(Self{handle:Some(handle),context:Some(context),notices:rx,chunk:Box::new([0;8192])})
    }
    fn raw(&self)->Handle{self.handle.as_ref().unwrap().0}
    fn receive_headers(&self,deadline:std::time::Instant)->Result<()>{
        #[cfg(test)]
        trace_http(format_args!("receive enter"));
        let received=unsafe{WinHttpReceiveResponse(self.raw(),null_mut())};
        #[cfg(test)]
        trace_http(format_args!("receive return ok={received}"));
        crate::progress::checkpoint()?;
        success(received,"Media API response unavailable")?;
        self.wait(HEADERS_AVAILABLE,deadline,"Media API response unavailable")?;
        Ok(())
    }
    fn wait(&self,expected:u32,deadline:std::time::Instant,message:&'static str)->Result<u32>{
        #[cfg(test)]
        trace_http(format_args!("wait stage={expected:#x}"));
        loop{
            crate::progress::checkpoint()?;
            if std::time::Instant::now()>=deadline{bail!("Media API response exceeded time limit");}
            let notice=self.notices.recv_timeout(std::time::Duration::from_millis(50));
            #[cfg(test)]
            if let Ok(n)=&notice{trace_http(format_args!("notice expected={expected:#x} actual={:#x} len={}",n.status,n.len));}
            match notice{
                Ok(n) if n.status==expected=>{crate::progress::checkpoint()?;return Ok(n.len);}
                Ok(n) if n.status==REQUEST_ERROR=>{crate::progress::checkpoint()?;bail!("{message}");}
                Ok(n) if n.status==HANDLE_CLOSING=>bail!("HTTP request unexpectedly closed"),
                Ok(_)=>{},
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>{
                    #[cfg(test)]
                    {
                        PENDING_HTTP_STAGES.with(|stages|stages.set(stages.get()|expected));
                        PENDING_HTTP_SIGNAL.with(|signal|{
                            let mut slot=signal.borrow_mut();
                            if slot.as_ref().is_some_and(|(stage,_)|*stage==expected){
                                if let Some((_,tx))=slot.take(){trace_http(format_args!("pending stage={expected:#x}"));let _=tx.send(());}
                            }
                        });
                    }
                },
                Err(_)=>bail!("HTTP completion channel unavailable"),
            }
        }
    }
}
impl AsyncRequest{
    fn close(&mut self)->Result<()>{
        let mut confirmed=true;
        if let Some(handle)=self.handle.take(){
            let h=handle.0;
            // Consume the RAII handle without its ordinary synchronous drop;
            // call close once, and never call another API on this handle.
            std::mem::forget(handle);
            #[cfg(test)]
            trace_http(format_args!("close enter"));
            let closed=unsafe{WinHttpCloseHandle(h)};
            #[cfg(test)]
            trace_http(format_args!("close return ok={closed}"));
            confirmed=confirm_close(closed!=0,&self.notices,&ASYNC_CLOSE_FAILED,std::time::Duration::from_secs(10));
            #[cfg(test)]
            if confirmed{HTTP_CLOSE_DRAINED.with(|count|count.set(count.get()+1));trace_http(format_args!("close drained"));}
        }
        if !confirmed{
            // Cannot prove that native access ended. Retain the allocations,
            // refuse subsequent async requests, and do not retry the handle.
            if let Some(context)=self.context.take(){std::mem::forget(context);}
            std::mem::forget(std::mem::replace(&mut self.chunk,Box::new([0;8192])));
            bail!("{CLOSE_FAILURE}");
        }
        Ok(())
    }
}
impl Drop for AsyncRequest{
    fn drop(&mut self){let _=self.close();}
}
pub struct WindowsGet{service:Service,ep:Endpoint,key:ApiKey,session:Internet,started:std::time::Instant,asynchronous:bool}
impl WindowsGet{
    /// Explicit HTTP opt-in is per invocation, never silently inferred.
    pub fn new(c:&ConnectionSettings,key:ApiKey,allow_http:bool)->Result<Self>{
        let ep=endpoint(c,allow_http)?;
        // Direct connection, no implicit proxy or alternate destination.
        let asynchronous=crate::progress::cancellation_active();
        if asynchronous{check_async_close_health()?;}
        let session=Internet::new(unsafe{WinHttpOpen(wide("DiscArchiveStudio").as_ptr(),1,null(),null(),if asynchronous{0x10000000}else{0})})?;
        success(unsafe{WinHttpSetTimeouts(session.0,5000,5000,10000,15000)},"Could not configure HTTP timeouts")?;
        Ok(Self{service:c.service,ep,key,session,started:std::time::Instant::now(),asynchronous})
    }
    fn get_async(&self,request:Internet)->Result<Vec<u8>>{
        let mut request=AsyncRequest::new(request)?;
        let deadline=self.started+std::time::Duration::from_secs(300);
        crate::progress::checkpoint()?;
        // WinHttpAddRequestHeaders is synchronous even on an async session.
        // The native request holds its own header copy. Clear the caller's
        // temporary secret buffer before any asynchronous operation starts.
        let mut headers=Vec::with_capacity(64+self.key.0.len());
        headers.extend("Accept: application/json\r\nX-Api-Key: ".encode_utf16());
        headers.extend(self.key.as_str().encode_utf16());headers.extend("\r\n".encode_utf16());
        let added=unsafe{WinHttpAddRequestHeaders(request.raw(),headers.as_ptr(),headers.len() as u32,0x20000000)};
        for b in &mut headers{unsafe{std::ptr::write_volatile(b,0)}}
        drop(headers);
        crate::progress::checkpoint()?;
        success(added,"Could not add media API request headers")?;
        let context=(&**request.context.as_ref().unwrap() as *const Notices) as usize;
        #[cfg(test)]
        trace_http(format_args!("send enter"));
        let sent=unsafe{WinHttpSendRequest(request.raw(),null(),0,null_mut(),0,0,context)};
        #[cfg(test)]
        trace_http(format_args!("send return ok={sent}"));
        crate::progress::checkpoint()?;
        success(sent,"Media API request could not be sent")?;
        request.wait(SEND_COMPLETE,deadline,"Media API request could not be sent")?;
        request.receive_headers(deadline)?;
        let mut status=0u32;let mut len=4u32;
        let queried=unsafe{WinHttpQueryHeaders(request.raw(),19|0x20000000,null(),(&mut status as *mut u32).cast(),&mut len,null_mut())};
        crate::progress::checkpoint()?;
        success(queried,"Could not read media API status")?;
        if status!=200{bail!("Media API returned HTTP {status}; redirects are not followed");}
        let mut body=Vec::new();
        let deadline=deadline.min(std::time::Instant::now()+std::time::Duration::from_secs(90));
        loop{
            crate::progress::checkpoint()?;
            let h=request.raw();
            #[cfg(test)]
            trace_http(format_args!("read enter"));
            let read=unsafe{WinHttpReadData(h,request.chunk.as_mut_ptr().cast(),request.chunk.len() as u32,null_mut())};
            #[cfg(test)]
            trace_http(format_args!("read return ok={read}"));
            crate::progress::checkpoint()?;
            success(read,"Media API response read failed")?;
            let n=request.wait(READ_COMPLETE,deadline,"Media API response read failed")? as usize;
            if n==0{break;}
            if n>request.chunk.len()||n>MAX_BODY-body.len(){bail!("Media API response exceeded size limit");}
            body.extend_from_slice(&request.chunk[..n]);
        }
        crate::progress::checkpoint()?;
        let closed=request.close();
        crate::progress::checkpoint()?;
        closed?;
        Ok(body)
    }
}
impl GetTransport for WindowsGet{
    fn get(&mut self,r:Request)->Result<Vec<u8>>{
        crate::progress::checkpoint()?;
        if matches!(r,Request::Files(0)){bail!("Invalid file request");}
        if self.asynchronous{check_async_close_health()?;}
        if self.started.elapsed()>std::time::Duration::from_secs(300){bail!("Media API review exceeded time limit");}
        let connection=Internet::new(unsafe{WinHttpConnect(self.session.0,wide(&self.ep.host).as_ptr(),self.ep.port,0)})?;
        crate::progress::checkpoint()?;
        let path=wide(&format!("{}{}",self.ep.base,r.path(self.service)));
        let request=Internet::new(unsafe{WinHttpOpenRequest(connection.0,wide("GET").as_ptr(),path.as_ptr(),null(),null(),null(),if self.ep.https{0x00800000}else{0})})?;
        // Disable cookies, automatic redirects and automatic authentication.
        // Normal Schannel certificate and hostname checks are not overridden.
        let disable:u32=1|2|4;
        success(unsafe{WinHttpSetOption(request.0,63,(&disable as *const u32).cast(),4)},"Could not disable HTTP redirection and ambient authentication")?;
        let high:u32=2;
        success(unsafe{WinHttpSetOption(request.0,77,(&high as *const u32).cast(),4)},"Could not disable automatic logon")?;
        crate::progress::checkpoint()?;
        if self.asynchronous{return self.get_async(request);}
        // Construct header directly in a single owned UTF-16 buffer.
        let mut headers:Vec<u16>=Vec::with_capacity(64+self.key.0.len());
        headers.extend("Accept: application/json\r\nX-Api-Key: ".encode_utf16());
        headers.extend(self.key.as_str().encode_utf16());headers.extend("\r\n".encode_utf16());
        let sent=unsafe{WinHttpSendRequest(request.0,headers.as_ptr(),headers.len() as u32,null_mut(),0,0,0)};
        for b in &mut headers{unsafe{std::ptr::write_volatile(b,0)}}
        // Clear the header first, then preserve a cancellation that
        // arrived while a synchronous native call was blocked.
        crate::progress::checkpoint()?;
        success(sent,"Media API request could not be sent")?;
        let received=unsafe{WinHttpReceiveResponse(request.0,null_mut())};
        crate::progress::checkpoint()?;
        success(received,"Media API response unavailable")?;
        let mut status=0u32;let mut len=4u32;
        let queried=unsafe{WinHttpQueryHeaders(request.0,19|0x20000000,null(),(&mut status as *mut u32).cast(),&mut len,null_mut())};
        crate::progress::checkpoint()?;
        success(queried,"Could not read media API status")?;
        if status!=200{bail!("Media API returned HTTP {status}; redirects are not followed");}
        let mut body=vec![];let mut chunk=[0u8;8192];
        let started=std::time::Instant::now();
        loop{
            crate::progress::checkpoint()?;
            if started.elapsed()>std::time::Duration::from_secs(90){bail!("Media API response exceeded time limit");}
            let mut n=0u32;
            let read=unsafe{WinHttpReadData(request.0,chunk.as_mut_ptr().cast(),chunk.len() as u32,&mut n)};
            crate::progress::checkpoint()?;
            success(read,"Media API response read failed")?;
            if n==0{break;}
            if n as usize>chunk.len()||n as usize>MAX_BODY-body.len(){bail!("Media API response exceeded size limit");}
            body.extend_from_slice(&chunk[..n as usize]);
        }
        Ok(body)
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn endpoint_and_credential_identity_are_bound_without_real_keys(){
        let mut c=ConnectionSettings{instance:"synthetic".into(),service:Service::Sonarr,base_url:"https://example.invalid:8443/sonarr".into(),scope:crate::media::Scope::All,mappings:vec![]};
        let ep=endpoint(&c,false).unwrap();assert_eq!(ep.host,"example.invalid");assert_eq!(ep.port,8443);assert_eq!(ep.base,"/sonarr");assert!(ep.https);
        let original=target(&c).unwrap();
        c.base_url="http://example.invalid:8989".into();
        assert!(endpoint(&c,false).is_err());assert!(endpoint(&c,true).is_ok());
        assert_ne!(original,target(&c).unwrap());
        c.base_url="https://[::1]:443/arr".into();assert_eq!(endpoint(&c,false).unwrap().host,"::1");
        c.base_url="https://host:0".into();assert!(endpoint(&c,false).is_err());
    }
    #[test]fn cancelled_native_transport_refuses_before_request(){
        use std::sync::{Arc,atomic::AtomicBool};
        let c=ConnectionSettings{instance:"synthetic".into(),service:Service::Sonarr,base_url:"https://example.invalid".into(),scope:crate::media::Scope::All,mappings:vec![]};
        let mut get=WindowsGet::new(&c,ApiKey::new("synthetic-fixture").unwrap(),false).unwrap();
        let flag=Arc::new(AtomicBool::new(true));
        let result=crate::progress::cancellable(flag,||get.get(Request::Status));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }
    #[test]fn close_confirmation_requires_final_notice_and_latches_failure(){
        use std::{sync::{atomic::AtomicBool,mpsc},time::Duration};
        let healthy=AtomicBool::new(false);
        let (tx,rx)=mpsc::channel();
        tx.send(Notice{status:REQUEST_ERROR,len:0}).unwrap();
        tx.send(Notice{status:HANDLE_CLOSING,len:0}).unwrap();
        assert!(confirm_close(true,&rx,&healthy,Duration::from_secs(1)));
        assert!(check_close_health(&healthy).is_ok());
        // Even a queued notice does not turn a failed native close into success.
        let failed=AtomicBool::new(false);
        tx.send(Notice{status:HANDLE_CLOSING,len:0}).unwrap();
        assert!(!confirm_close(false,&rx,&failed,Duration::from_secs(1)));
        assert!(check_close_health(&failed).unwrap_err().to_string().contains("restart"));
        assert_eq!(rx.try_recv().unwrap().status,HANDLE_CLOSING);
        let timed_out=AtomicBool::new(false);
        tx.send(Notice{status:REQUEST_ERROR,len:0}).unwrap();
        assert!(!confirm_close(true,&rx,&timed_out,Duration::from_millis(5)));
        assert!(check_close_health(&timed_out).is_err());
        let disconnected=AtomicBool::new(false);drop(tx);
        assert!(!confirm_close(true,&rx,&disconnected,Duration::from_secs(1)));
        assert!(check_close_health(&disconnected).is_err());
        // Local latches only: never poison the process-global native tests.
        assert!(check_async_close_health().is_ok());
    }
    #[test]fn async_transport_cancels_pending_send(){assert_pending_http_cancel(SEND_COMPLETE,"send");}
    #[test]fn async_transport_cancels_pending_headers(){assert_pending_http_cancel(HEADERS_AVAILABLE,"headers");}
    #[test]fn async_transport_cancels_pending_body(){assert_pending_http_cancel(READ_COMPLETE,"body");}
    // This harness is compiled only into unit tests. It cannot accept an
    // external address or real credential. A streamed one-byte POST makes
    // send completion observable before the entire request has been sent;
    // it exercises the same native receive_headers/wait/Drop as production.
    // Production provider requests remain bodyless GET only.
    fn streamed_loopback_headers(port:u16)->Result<Vec<u8>>{
        static PAYLOAD:[u8;1]=[b'x'];
        let session=Internet::new(unsafe{WinHttpOpen(wide("DiscArchiveStudioTest").as_ptr(),1,null(),null(),0x10000000)})?;
        success(unsafe{WinHttpSetTimeouts(session.0,5000,5000,10000,15000)},"Fixture timeout setup failed")?;
        let connection=Internet::new(unsafe{WinHttpConnect(session.0,wide("127.0.0.1").as_ptr(),port,0)})?;
        let raw=Internet::new(unsafe{WinHttpOpenRequest(connection.0,wide("POST").as_ptr(),wide("/fixture").as_ptr(),null(),null(),null(),0)})?;
        let disable:u32=1|2|4;
        success(unsafe{WinHttpSetOption(raw.0,63,(&disable as *const u32).cast(),4)},"Fixture feature setup failed")?;
        let high:u32=2;
        success(unsafe{WinHttpSetOption(raw.0,77,(&high as *const u32).cast(),4)},"Fixture logon setup failed")?;
        let request=AsyncRequest::new(raw)?;
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(30);
        let context=(&**request.context.as_ref().unwrap() as *const Notices) as usize;
        trace_http(format_args!("stream send enter"));
        let sent=unsafe{WinHttpSendRequest(request.raw(),null(),0,null_mut(),0,1,context)};
        trace_http(format_args!("stream send return ok={sent}"));
        success(sent,"Fixture send failed")?;
        request.wait(SEND_COMPLETE,deadline,"Fixture send completion failed")?;
        trace_http(format_args!("stream write enter"));
        let written=unsafe{WinHttpWriteData(request.raw(),PAYLOAD.as_ptr().cast(),1,null_mut())};
        trace_http(format_args!("stream write return ok={written}"));
        success(written,"Fixture write failed")?;
        if request.wait(WRITE_COMPLETE,deadline,"Fixture write completion failed")?!=4{
            bail!("Unexpected fixture write completion notification size");
        }
        request.receive_headers(deadline)?;
        Ok(Vec::new())
    }
    fn assert_pending_http_cancel(stage:u32,label:&'static str){
        use std::{io::{Read,Write},net::TcpListener,sync::{Arc,atomic::{AtomicBool,Ordering},mpsc},time::{Duration,Instant}};
        {
            let server=TcpListener::bind("127.0.0.1:0").unwrap();
            let port=server.local_addr().unwrap().port();
            server.set_nonblocking(true).unwrap();
            let flag=Arc::new(AtomicBool::new(false));let cancel=flag.clone();
            let (done,wait)=mpsc::channel::<()>();
            let (pending_tx,pending_rx)=mpsc::channel::<()>();
            let worker=std::thread::spawn(move||{
                let start=Instant::now();
                let (mut stream,_)=loop{match server.accept(){Ok(v)=>break v,Err(e) if e.kind()==std::io::ErrorKind::WouldBlock&&start.elapsed()<Duration::from_secs(10)=>std::thread::sleep(Duration::from_millis(20)),Err(_)=>panic!("Loopback fixture accept failed")}};
                // Windows accepted sockets may inherit nonblocking mode.
                stream.set_nonblocking(false).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request=Vec::new();let mut b=[0;1024];
                let header_end=loop{
                    if let Some(end)=request.windows(4).position(|v|v==b"\r\n\r\n"){break end+4;}
                    let n=stream.read(&mut b).unwrap();assert!(n>0);request.extend_from_slice(&b[..n]);assert!(request.len()<16384);
                };
                let received=String::from_utf8(request[..header_end].to_vec()).unwrap().to_ascii_lowercase();
                if stage==HEADERS_AVAILABLE{
                    assert!(received.starts_with("post /fixture http/"));
                    assert!(received.contains("content-length: 1"));
                    assert!(!received.contains("x-api-key:"));
                    if request.len()==header_end{let mut payload=[0u8;1];stream.read_exact(&mut payload).unwrap();assert_eq!(payload,[b'x']);}
                    else{assert_eq!(&request[header_end..],b"x");}
                    eprintln!("NATIVE_HTTP_FIXTURE stage=headers upload_received=true");
                }else{
                    assert!(received.contains("x-api-key: synthetic-fixture"));
                    assert!(received.starts_with("get /arr/api/v3/system/status http/"));
                }
                // The previous trace proved a partial final header can
                // leave SENDREQUEST_COMPLETE pending. Keep that exact
                // fixture as an independent send-completion regression.
                // For the later header stage, the independent streamed
                // loopback fixture has received its one-byte payload.
                // Never equate the send wait with HEADERS_AVAILABLE.
                let prefix:&[u8]=match stage{
                    SEND_COMPLETE=>b"HTTP/1.1 200 OK\r\nContent-Length: 16384\r\n",
                    HEADERS_AVAILABLE=>b"HTTP/1.1 200 OK\r\nContent-Length: 16384\r\n",
                    READ_COMPLETE=>b"HTTP/1.1 200 OK\r\nContent-Length: 16384\r\nConnection: close\r\n\r\n",
                    _=>unreachable!(),
                };
                stream.write_all(prefix).unwrap();
                eprintln!("NATIVE_HTTP_FIXTURE stage={label} prefix_sent=true");
                // Do not cancel until the request worker has actually timed
                // out waiting for the specific expected completion callback.
                // The fallback still releases the fixture on failure.
                let pending=pending_rx.recv_timeout(Duration::from_secs(10)).is_ok();
                eprintln!("NATIVE_HTTP_FIXTURE stage={label} pending_signal={pending}");
                let at=Instant::now();
                cancel.store(true,Ordering::Relaxed);
                let returned=wait.recv_timeout(Duration::from_secs(5)).is_ok();
                (pending,returned,at.elapsed())
            });
            let c=ConnectionSettings{instance:"synthetic".into(),service:Service::Sonarr,base_url:format!("http://127.0.0.1:{port}/arr"),scope:crate::media::Scope::All,mappings:vec![]};
            HTTP_TRACE.with(|v|v.set(true));
            PENDING_HTTP_STAGES.with(|stages|stages.set(0));
            HTTP_CLOSE_DRAINED.with(|count|count.set(0));
            PENDING_HTTP_SIGNAL.with(|slot|*slot.borrow_mut()=Some((stage,pending_tx)));
            let result=crate::progress::cancellable(flag,||{
                if stage==HEADERS_AVAILABLE{return streamed_loopback_headers(port);}
                let mut get=WindowsGet::new(&c,ApiKey::new("synthetic-fixture").unwrap(),true)?;
                assert!(get.asynchronous);
                get.get(Request::Status)
            });
            HTTP_TRACE.with(|v|v.set(false));
            PENDING_HTTP_SIGNAL.with(|slot|{slot.borrow_mut().take();});
            let _=done.send(());
            let (pending,returned,elapsed)=worker.join().unwrap();
            eprintln!("NATIVE_HTTP_OUTCOME stage={label} pending={pending} returned={returned} stages={:#x} drained={} cancelled={}",PENDING_HTTP_STAGES.with(|v|v.get()),HTTP_CLOSE_DRAINED.with(|v|v.get()),result.as_ref().err().is_some_and(|e|e.to_string().contains("cancelled")));
            assert!(pending,"Expected genuinely pending HTTP operation at {label}");
            assert!(result.unwrap_err().to_string().contains("cancelled"));
            assert!(returned,"Native HTTP did not cancel before fixture closed at {label}");
            assert_ne!(PENDING_HTTP_STAGES.with(|stages|stages.get()&stage),0);
            assert_eq!(HTTP_CLOSE_DRAINED.with(|count|count.get()),1,"Expected final HANDLE_CLOSING drain at {label}");
            println!("NATIVE_HTTP_CANCEL_MEASUREMENT stage={label} elapsed_ms={} close_drained=true",elapsed.as_millis());
        }
    }
    #[test]fn native_transport_gets_loopback_and_refuses_redirect(){
        use std::{io::{Read,Write},net::TcpListener,time::Duration};
        for (status,asynchronous) in [("200 OK",false),("302 Found",false),("200 OK",true),("302 Found",true)]{
            let server=TcpListener::bind("127.0.0.1:0").unwrap();
            let port=server.local_addr().unwrap().port();
            server.set_nonblocking(true).unwrap();
            let worker=std::thread::spawn(move||{
                let start=std::time::Instant::now();
                let (mut stream,_)=loop{match server.accept(){Ok(v)=>break v,Err(e) if e.kind()==std::io::ErrorKind::WouldBlock&&start.elapsed()<Duration::from_secs(10)=>std::thread::sleep(Duration::from_millis(20)),Err(_)=>panic!("Loopback fixture accept failed")}};
                // Windows accepted sockets can inherit the listener's nonblocking
                // mode. Explicitly restore blocking I/O before reading the request.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request=vec![];
                let mut b=[0;1024];
                while !request.ends_with(b"\r\n\r\n"){let n=stream.read(&mut b).unwrap();assert!(n>0);request.extend_from_slice(&b[..n]);assert!(request.len()<16384);}
                let req=String::from_utf8(request).unwrap().to_ascii_lowercase();
                assert!(req.starts_with("get /arr/api/v3/system/status http/"));assert!(req.contains("x-api-key: synthetic-fixture"));
                let payload="{}";
                let response=format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: /unexpected\r\nConnection: close\r\n\r\n{payload}",payload.len());
                stream.write_all(response.as_bytes()).unwrap();
            });
            let c=ConnectionSettings{instance:"synthetic".into(),service:Service::Sonarr,base_url:format!("http://127.0.0.1:{port}/arr"),scope:crate::media::Scope::All,mappings:vec![]};
            let run=||{let mut get=WindowsGet::new(&c,ApiKey::new("synthetic-fixture").unwrap(),true)?;assert_eq!(get.asynchronous,asynchronous);get.get(Request::Status)};
            let result=if asynchronous{crate::progress::cancellable(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),run)}else{run()};
            worker.join().unwrap();
            if status.starts_with("200"){assert_eq!(result.unwrap(),b"{}");}else{assert!(result.is_err());}
        }
    }
}
