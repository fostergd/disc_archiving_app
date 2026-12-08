//! Targeted cancellation of pending overlapped source checksum reads on Windows.
//! No thread termination, shared-handle close, or cancellation of unrelated I/O.
//! The file, buffer, event and OVERLAPPED stay live until completion, even on cancel.
//! File open, metadata, synchronous WinHTTP and driver completion can still block.
use anyhow::{bail,Result};
use sha2::{Digest,Sha256};
use std::{ffi::c_void,fs::{File,OpenOptions},io,os::windows::{fs::OpenOptionsExt,io::{AsRawHandle,FromRawHandle,OwnedHandle}},path::Path,ptr::{null,null_mut}};
type Handle=*mut c_void;
#[repr(C)]
struct Overlapped{internal:usize,internal_high:usize,offset:u32,offset_high:u32,event:Handle}
#[link(name="kernel32")]
extern "system"{
    fn CreateEventW(attributes:*const c_void,manual:i32,initial:i32,name:*const u16)->Handle;
    fn ReadFile(file:Handle,buffer:*mut c_void,len:u32,read:*mut u32,overlapped:*mut Overlapped)->i32;
    fn GetOverlappedResultEx(file:Handle,overlapped:*mut Overlapped,read:*mut u32,millis:u32,alertable:i32)->i32;
    fn GetOverlappedResult(file:Handle,overlapped:*mut Overlapped,read:*mut u32,wait:i32)->i32;
    fn CancelIoEx(file:Handle,overlapped:*mut Overlapped)->i32;
}
const OVERLAPPED_FLAG:u32=0x40000000;
const ERROR_HANDLE_EOF:i32=38;
const ERROR_IO_PENDING:i32=997;
const WAIT_TIMEOUT:i32=258;
fn event()->Result<OwnedHandle>{
    let h=unsafe{CreateEventW(null(),1,0,null())};
    if h.is_null(){return Err(io::Error::last_os_error().into());}
    Ok(unsafe{OwnedHandle::from_raw_handle(h)})
}
// A pending request owns an exclusive borrow of its OVERLAPPED until completion.
// Drop is a backstop for early return/unwind; it never frees an in-flight buffer.
struct Pending<'a>{file:Handle,op:&'a mut Overlapped,active:bool}
impl Drop for Pending<'_>{
    fn drop(&mut self){
        if self.active{
            let mut ignored=0;
            unsafe{
                CancelIoEx(self.file,self.op);
                GetOverlappedResult(self.file,self.op,&mut ignored,1);
            }
        }
    }
}
#[cfg(test)]
thread_local!{static TIMEOUTS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}
fn read_chunk(file:&File,event:&OwnedHandle,offset:u64,buf:&mut [u8])->Result<usize>{
    crate::progress::checkpoint()?;
    let mut op=Overlapped{internal:0,internal_high:0,offset:offset as u32,offset_high:(offset>>32) as u32,event:event.as_raw_handle()};
    let h=file.as_raw_handle();
    let len=u32::try_from(buf.len())?;
    let result=unsafe{ReadFile(h,buf.as_mut_ptr().cast(),len,null_mut(),&mut op)};
    if result==0{
        let e=io::Error::last_os_error();
        if e.raw_os_error()==Some(ERROR_HANDLE_EOF){crate::progress::checkpoint()?;return Ok(0);}
        if e.raw_os_error()!=Some(ERROR_IO_PENDING){crate::progress::checkpoint()?;return Err(e.into());}
    }
    let mut pending=Pending{file:h,op:&mut op,active:true};
    loop{
        // A cancellation return drops the guard, which requests targeted
        // cancellation and waits for the kernel to finish with the buffer.
        crate::progress::checkpoint()?;
        let mut n=0u32;
        let ok=unsafe{GetOverlappedResultEx(h,pending.op,&mut n,50,0)};
        if ok!=0{
            pending.active=false;
            crate::progress::checkpoint()?;
            if n>len{bail!("Invalid Windows checksum read length");}
            return Ok(n as usize);
        }
        let e=io::Error::last_os_error();
        if e.raw_os_error()==Some(WAIT_TIMEOUT){
            #[cfg(test)]
            TIMEOUTS.with(|v|v.set(v.get()+1));
            continue;
        }
        // Even an unexpected result drains the operation via the guard.
        crate::progress::checkpoint()?;
        if e.raw_os_error()==Some(ERROR_HANDLE_EOF){return Ok(0);}
        return Err(e.into());
    }
}
pub(crate) fn digest(path:&Path,mut on_bytes:impl FnMut(u64))->Result<String>{
    crate::progress::checkpoint()?;
    let file=crate::progress::io_boundary(||OpenOptions::new().read(true).custom_flags(OVERLAPPED_FLAG).open(path))??;
    let event=event()?;
    let mut hash=Sha256::new();let mut offset=0u64;
    let mut buf=vec![0u8;1024*1024];
    loop{
        let n=read_chunk(&file,&event,offset,&mut buf)?;
        if n==0{break;}
        hash.update(&buf[..n]);offset=offset.checked_add(n as u64).ok_or_else(||anyhow::anyhow!("Checksum offset overflow"))?;
        on_bytes(n as u64);
    }
    crate::progress::checkpoint()?;
    Ok(format!("{:x}",hash.finalize()))
}
#[cfg(test)]
mod tests{
    use super::*;
    use std::{sync::{Arc,atomic::{AtomicBool,Ordering},mpsc},time::{Duration,Instant}};
    #[test]
    fn cancellable_digest_matches_normal_digest_and_preserves_cancellation(){
        let t=tempfile::tempdir().unwrap();let path=t.path().join("synthetic.bin");
        let bytes=(0..2_100_123usize).map(|n|(n%251) as u8).collect::<Vec<_>>();
        std::fs::write(&path,&bytes).unwrap();
        let expected=crate::digest(&path).unwrap();
        let flag=Arc::new(AtomicBool::new(false));let mut count=0;
        let actual=crate::progress::cancellable(flag.clone(),||crate::digest_counted(&path,|n|count+=n)).unwrap();
        assert_eq!(actual,expected);assert_eq!(count,bytes.len() as u64);
        flag.store(true,Ordering::Relaxed);
        assert!(crate::progress::cancellable(flag,||crate::digest(&path)).unwrap_err().to_string().contains("cancelled"));
    }
    #[test]
    fn pending_native_read_is_cancelled_before_fixture_closes(){
        #[link(name="kernel32")]
        extern "system"{
            fn CreateNamedPipeW(name:*const u16,mode:u32,pipe_mode:u32,max_instances:u32,out_size:u32,in_size:u32,timeout:u32,attributes:*const c_void)->Handle;
            fn ConnectNamedPipe(pipe:Handle,overlapped:*mut Overlapped)->i32;
        }
        let name=format!(r"\\.\pipe\das-checksum-cancel-{}",std::process::id());
        let wide=name.encode_utf16().chain(std::iter::once(0)).collect::<Vec<_>>();
        let h=unsafe{CreateNamedPipeW(wide.as_ptr(),2,0,1,4096,4096,0,null())};
        assert_ne!(h as isize,-1,"Named pipe fixture failed");
        let server=unsafe{File::from_raw_handle(h)};
        let client=OpenOptions::new().read(true).custom_flags(OVERLAPPED_FLAG).open(&name).unwrap();
        let connected=unsafe{ConnectNamedPipe(server.as_raw_handle(),null_mut())};
        if connected==0{assert_eq!(io::Error::last_os_error().raw_os_error(),Some(535));}
        let flag=Arc::new(AtomicBool::new(false));let cancel=flag.clone();
        let (done,wait)=mpsc::channel::<()>();
        let worker=std::thread::spawn(move||{
            // Keep the pipe open with no data. The deadline is a fixture
            // fallback so a failed cancellation test cannot hang forever.
            std::thread::sleep(Duration::from_millis(250));
            cancel.store(true,Ordering::Relaxed);
            let _=wait.recv_timeout(Duration::from_secs(5));
            drop(server);
        });
        let event=event().unwrap();let mut buf=[0u8;64];
        TIMEOUTS.with(|v|v.set(0));
        let start=Instant::now();
        let result=crate::progress::cancellable(flag,||read_chunk(&client,&event,0,&mut buf));
        let elapsed=start.elapsed();
        let _=done.send(());worker.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(TIMEOUTS.with(|v|v.get())>0,"Expected genuinely pending native read");
        assert!(elapsed<Duration::from_secs(4),"Cancellation did not interrupt the pending read: {elapsed:?}");
        println!("NATIVE_READ_CANCEL_MEASUREMENT elapsed_ms={}",elapsed.as_millis());
    }
}
