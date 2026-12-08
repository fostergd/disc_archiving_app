//! Windows native credential storage and direct WinHTTP GET transport.
use super::*;
use std::{ffi::c_void,ptr::{null,null_mut}};
type Handle=*mut c_void;
type Bool=i32;
#[repr(C)]
struct Credential{
    flags:u32,kind:u32,target:*mut u16,comment:*mut u16,last_written:[u32;2],
    blob_size:u32,blob:*mut u8,persist:u32,attribute_count:u32,
    attributes:*mut c_void,target_alias:*mut u16,user:*mut u16,
}
#[link(name="advapi32")]
extern "system"{
    fn CredWriteW(c:*const Credential,flags:u32)->Bool;
    fn CredReadW(target:*const u16,kind:u32,flags:u32,out:*mut *mut Credential)->Bool;
    fn CredDeleteW(target:*const u16,kind:u32,flags:u32)->Bool;
    fn CredFree(p:*mut c_void);
}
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
pub fn store_key(c:&ConnectionSettings,key:&ApiKey)->Result<()>{
    let mut t=target(c)?;let mut user=wide("Disc Archive Studio");
    let value=Credential{flags:0,kind:1,target:t.as_mut_ptr(),comment:null_mut(),last_written:[0;2],
        blob_size:key.0.len() as u32,blob:key.0.as_ptr() as *mut u8,persist:2,attribute_count:0,attributes:null_mut(),target_alias:null_mut(),user:user.as_mut_ptr()};
    success(unsafe{CredWriteW(&value,0)},"Windows Credential Manager could not store the API key")
}
pub fn load_key(c:&ConnectionSettings)->Result<ApiKey>{
    let t=target(c)?;let mut p=null_mut();
    success(unsafe{CredReadW(t.as_ptr(),1,0,&mut p)},"No accessible API key for this connection")?;
    if p.is_null(){bail!("Invalid credential response");}
    struct Owned(*mut Credential);
    impl Drop for Owned{fn drop(&mut self){unsafe{
        let value=&*self.0;
        if !value.blob.is_null()&&value.blob_size<=256{for i in 0..value.blob_size as usize{std::ptr::write_volatile(value.blob.add(i),0);}}
        CredFree(self.0.cast());
    }}}
    let guard=Owned(p);
    let value=unsafe{&*guard.0};
    if value.blob.is_null()||value.blob_size==0||value.blob_size>256{bail!("Invalid stored API key");}
    let bytes=unsafe{std::slice::from_raw_parts(value.blob,value.blob_size as usize)};
    ApiKey::new(std::str::from_utf8(bytes).map_err(|_|anyhow::anyhow!("Invalid stored API key"))?)
}
/// The OS password field is deliberately outside egui's text editing,
/// selection, copy and undo history. The dialog itself never persists a key.
/// Return false on cancel without replacing an existing credential.
pub fn prompt_and_store_key(c:&ConnectionSettings)->Result<bool>{
    let _=endpoint(c,true)?;
    let mut prompt_target=target(c)?;prompt_target.pop();
    prompt_target.extend("/Prompt".encode_utf16());prompt_target.push(0);
    let caption=wide("Disc Archive Studio - media API key");
    let message=wide(&format!("Enter the {} API key for {} in the password field. Do not enter your Windows password. OK stores the key in your Windows Credential Manager.",c.service.label(),c.base_url));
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
    store_key(c,&key)?;Ok(true)
}
pub fn delete_key(c:&ConnectionSettings)->Result<()>{
    let t=target(c)?;success(unsafe{CredDeleteW(t.as_ptr(),1,0)},"Windows Credential Manager could not remove the API key")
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
pub struct WindowsGet{service:Service,ep:Endpoint,key:ApiKey,session:Internet,started:std::time::Instant}
impl WindowsGet{
    /// Explicit HTTP opt-in is per invocation, never silently inferred.
    pub fn new(c:&ConnectionSettings,key:ApiKey,allow_http:bool)->Result<Self>{
        let ep=endpoint(c,allow_http)?;
        // Direct connection, no implicit proxy or alternate destination.
        let session=Internet::new(unsafe{WinHttpOpen(wide("DiscArchiveStudio").as_ptr(),1,null(),null(),0)})?;
        success(unsafe{WinHttpSetTimeouts(session.0,5000,5000,10000,15000)},"Could not configure HTTP timeouts")?;
        Ok(Self{service:c.service,ep,key,session,started:std::time::Instant::now()})
    }
}
impl GetTransport for WindowsGet{
    fn get(&mut self,r:Request)->Result<Vec<u8>>{
        crate::progress::checkpoint()?;
        if matches!(r,Request::Files(0)){bail!("Invalid file request");}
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
    #[test]fn native_transport_gets_loopback_and_refuses_redirect(){
        use std::{io::{Read,Write},net::TcpListener,time::Duration};
        for status in ["200 OK","302 Found"]{
            let server=TcpListener::bind("127.0.0.1:0").unwrap();
            let port=server.local_addr().unwrap().port();
            server.set_nonblocking(true).unwrap();
            let worker=std::thread::spawn(move||{
                let start=std::time::Instant::now();
                let (mut stream,_)=loop{match server.accept(){Ok(v)=>break v,Err(e) if e.kind()==std::io::ErrorKind::WouldBlock&&start.elapsed()<Duration::from_secs(10)=>std::thread::sleep(Duration::from_millis(20)),Err(_)=>panic!("Loopback fixture accept failed")}};
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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
            let mut get=WindowsGet::new(&c,ApiKey::new("synthetic-fixture").unwrap(),true).unwrap();
            let result=get.get(Request::Status);
            worker.join().unwrap();
            if status.starts_with("200"){assert_eq!(result.unwrap(),b"{}");}else{assert!(result.is_err());}
        }
    }
}
