//! Optional per-worker, read-only activity telemetry. It is never evidence of
//! successful verification, image publication or physical recording.
use std::{cell::RefCell,time::{Duration,Instant}};

#[derive(Debug,Clone,Copy,PartialEq,Eq,serde::Serialize)]
pub enum Unit{Bytes,Files}
#[derive(Debug,Clone,Copy,PartialEq,Eq,serde::Serialize)]
pub struct Event{
    pub stage:&'static str,
    pub done:u64,
    pub total:Option<u64>,
    pub unit:Unit,
}
thread_local!{static SINK:RefCell<Option<Box<dyn FnMut(Event)>>> = RefCell::new(None);}
pub fn scoped<T>(sink:impl FnMut(Event)+'static,work:impl FnOnce()->T)->T{
    struct Restore(Option<Box<dyn FnMut(Event)>>);
    impl Drop for Restore{
        fn drop(&mut self){SINK.with(|s|*s.borrow_mut()=self.0.take());}
    }
    let _restore=Restore(SINK.with(|s|s.replace(Some(Box::new(sink)))));
    work()
}
thread_local!{static CANCEL:RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = RefCell::new(None);}
pub fn cancellable<T>(flag:std::sync::Arc<std::sync::atomic::AtomicBool>,work:impl FnOnce()->T)->T{
    struct Restore(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);
    impl Drop for Restore{fn drop(&mut self){CANCEL.with(|s|*s.borrow_mut()=self.0.take());}}
    let _restore=Restore(CANCEL.with(|s|s.replace(Some(flag))));
    #[cfg(windows)]
    let _native_scope=native_io::Scope::new();
    work()
}
#[cfg(windows)]
pub(crate) fn cancellation_active()->bool{CANCEL.with(|s|s.borrow().is_some())}
pub fn checkpoint()->anyhow::Result<()>{
    if CANCEL.with(|s|s.borrow().as_ref().is_some_and(|f|f.load(std::sync::atomic::Ordering::Relaxed))){anyhow::bail!("Media review cancelled");}Ok(())
}
// Only explicitly identified read-only operations may be armed. Never wrap
// persistence, SQLite, recording, async WinHTTP or overlapped completion.
pub(crate) fn native_read_boundary<T>(operation:impl FnOnce()->T)->anyhow::Result<T>{
    checkpoint()?;
    #[cfg(windows)]
    let armed=native_io::arm()?;
    checkpoint()?;
    let result=operation();
    #[cfg(windows)]
    drop(armed);
    checkpoint()?;
    Ok(result)
}
// Preserve the original uncancelled I/O error and cancellation precedence.
pub(crate) fn io_boundary<T>(operation:impl FnOnce()->std::io::Result<T>)->anyhow::Result<std::io::Result<T>>{
    native_read_boundary(operation)
}
#[cfg(windows)]
mod native_io{
    use super::*;
    use std::{ffi::c_void,io,os::windows::io::{AsRawHandle,FromRawHandle,OwnedHandle},sync::{Arc,Mutex,atomic::{AtomicBool,Ordering},mpsc},thread};
    #[link(name="kernel32")]
    extern "system"{
        fn GetCurrentThreadId()->u32;
        fn OpenThread(access:u32,inherit:i32,id:u32)->*mut c_void;
        fn CancelSynchronousIo(thread:*mut c_void)->i32;
    }
    // A single lazy watcher per cancellation scope, not one thread per file.
    // The target handle is to this worker, not a reusable thread ID.
    #[derive(Default)]
    struct State{depth:usize,suspended:bool,#[cfg(test)] successful:usize,#[cfg(test)] polls:usize,#[cfg(test)] attempts:usize}
    struct Watcher{state:Arc<Mutex<State>>,stop:mpsc::Sender<()>,join:Option<thread::JoinHandle<()>>}
    impl Watcher{
        fn new(flag:Arc<AtomicBool>)->anyhow::Result<Self>{
            // THREAD_TERMINATE is the access right required by
            // CancelSynchronousIo; no thread termination API is used.
            let raw=unsafe{OpenThread(1,0,GetCurrentThreadId())};
            if raw.is_null(){return Err(io::Error::last_os_error().into());}
            let handle=unsafe{OwnedHandle::from_raw_handle(raw)};
            let state=Arc::new(Mutex::new(State::default()));let shared=state.clone();
            let (stop,rx)=mpsc::channel();
            let join=thread::Builder::new().name("das-read-cancel".into()).spawn(move||{
                while let Err(mpsc::RecvTimeoutError::Timeout)=rx.recv_timeout(Duration::from_millis(50)){
                    if !flag.load(Ordering::Relaxed){continue;}
                    // Serialize cancellation with disarming. No cancellation
                    // call can race into a later unrelated worker operation.
                    #[allow(unused_mut)]
                    let mut state=shared.lock().unwrap_or_else(|e|e.into_inner());
                    #[cfg(test)]
                    {state.polls+=1;}
                    if state.depth!=0&&!state.suspended{
                        #[cfg(test)]
                        {state.attempts+=1;}
                        let ok=unsafe{CancelSynchronousIo(handle.as_raw_handle())};
                        #[cfg(test)]
                        if ok!=0{state.successful+=1;}
                        #[cfg(not(test))]
                        let _=ok;
                        // ERROR_NOT_FOUND is possible before the OS call starts;
                        // retry only while the same read-only boundary is armed.
                    }
                }
            })?;
            Ok(Self{state,stop,join:Some(join)})
        }
    }
    impl Drop for Watcher{
        fn drop(&mut self){let _=self.stop.send(());if let Some(j)=self.join.take(){let _=j.join();}}
    }
    thread_local!{static WATCH:RefCell<Option<Watcher>>=const{RefCell::new(None)};}
    pub(super) struct Scope(Option<Watcher>);
    impl Scope{
        pub(super) fn new()->Self{
            let prior=WATCH.with(|w|w.borrow_mut().take());
            // Moving the outer watcher out of TLS is not sufficient: its
            // thread would still see an armed outer boundary. Suspend under
            // the same lock used by CancelSynchronousIo before inner work.
            if let Some(w)=&prior{w.state.lock().unwrap_or_else(|e|e.into_inner()).suspended=true;}
            Self(prior)
        }
    }
    impl Drop for Scope{
        fn drop(&mut self){
            let current=WATCH.with(|w|w.borrow_mut().take());
            drop(current); // join inner watcher before restoring the outer
            if let Some(w)=&self.0{w.state.lock().unwrap_or_else(|e|e.into_inner()).suspended=false;}
            WATCH.with(|w|*w.borrow_mut()=self.0.take());
        }
    }
    pub(super) struct Arm(Arc<Mutex<State>>);
    impl Drop for Arm{
        fn drop(&mut self){let mut state=self.0.lock().unwrap_or_else(|e|e.into_inner());state.depth-=1;}
    }
    pub(super) fn arm()->anyhow::Result<Option<Arm>>{
        let Some(flag)=CANCEL.with(|c|c.borrow().clone())else{return Ok(None);};
        WATCH.with(|slot|{
            let mut slot=slot.borrow_mut();
            if slot.is_none(){*slot=Some(Watcher::new(flag)?);}
            let state=slot.as_ref().unwrap().state.clone();
            state.lock().unwrap_or_else(|e|e.into_inner()).depth+=1;
            Ok(Some(Arm(state)))
        })
    }
    #[cfg(test)]
    pub(super) fn isolation_regression(){
        fn observe_poll(state:&Arc<Mutex<State>>){
            let before=state.lock().unwrap().polls;
            let deadline=Instant::now()+Duration::from_secs(5);
            while state.lock().unwrap().polls==before{
                assert!(Instant::now()<deadline,"Watcher did not observe cancellation");
                thread::sleep(Duration::from_millis(10));
            }
        }
        let outer=Arc::new(AtomicBool::new(false));let inner=Arc::new(AtomicBool::new(false));
        assert!(WATCH.with(|w|w.borrow().is_none()));
        cancellable(outer.clone(),||{
            let start=Instant::now();
            for _ in 0..100_000{assert_eq!(io_boundary(||Ok(7)).unwrap().unwrap(),7);}
            println!("NATIVE_IO_BOUNDARY_MEASUREMENT operations=100000 elapsed_us={}",start.elapsed().as_micros());
            let arm=arm().unwrap().unwrap();let state=arm.0.clone();
            assert_eq!(state.lock().unwrap().depth,1);
            cancellable(inner.clone(),||{
                outer.store(true,Ordering::Relaxed);
                observe_poll(&state);
                {let s=state.lock().unwrap();assert!(s.suspended);assert_eq!(s.attempts,0);}
                assert!(checkpoint().is_ok());
                let inner_arm=self::arm().unwrap().unwrap();let inner_state=inner_arm.0.clone();
                assert!(!Arc::ptr_eq(&inner_state,&state));
                drop(inner_arm);
                inner.store(true,Ordering::Relaxed);
                observe_poll(&inner_state);
                {let s=inner_state.lock().unwrap();assert_eq!(s.depth,0);assert_eq!(s.attempts,0);}
                assert!(checkpoint().is_err());
            });
            // Parent cancellation is restored. Disarm immediately; the
            // parent is permitted to target only its own armed boundary.
            drop(arm);
            assert!(checkpoint().is_err());
            let s=state.lock().unwrap();assert!(!s.suspended);assert_eq!(s.depth,0);
        });
        assert!(WATCH.with(|w|w.borrow().is_none()));assert!(checkpoint().is_ok());
        println!("NATIVE_IO_SCOPE_ISOLATION_PASS nested=true disarmed=true joined=true");
    }
    #[cfg(test)]
    pub(super) fn successful()->usize{
        WATCH.with(|w|w.borrow().as_ref().map_or(0,|w|w.state.lock().unwrap_or_else(|e|e.into_inner()).successful))
    }
}
pub fn report(stage:&'static str,done:u64,total:Option<u64>,unit:Unit){
    if total.is_some_and(|n|done>n){return;}
    SINK.with(|s|{if let Some(sink)=s.borrow_mut().as_mut(){sink(Event{stage,done,total,unit});}});
}
pub fn stage(name:&'static str){report(name,0,None,Unit::Files);}
#[derive(Debug,Clone,Copy)]
pub struct Snapshot{
    pub event:Event,
    first:Instant,
    initial:u64,
    updated:Instant,
    observed:Instant,
}
impl Snapshot{
    pub fn new(event:Event,now:Instant)->Self{Self{event,first:now,initial:event.done,updated:now,observed:now}}
    pub fn observe(&mut self,event:Event,now:Instant){
        // Reject malformed counters without resetting a valid measurement.
        if now<self.observed||event.total.is_some_and(|total|event.done>total){return;}
        self.observed=now;
        if self.event.stage!=event.stage||self.event.total!=event.total||self.event.unit!=event.unit||event.done<self.event.done{
            *self=Self::new(event,now);
        }else if event.done>self.event.done{
            self.event=event;self.updated=now;
        }
    }
    pub fn fraction(&self)->Option<f32>{
        display_fraction(self.event.done,self.event.total?)

    }
    pub fn byte_rate(&self,now:Instant)->Option<f64>{
        // File-count stages can provide ETA too, but must never be
        // represented as byte throughput.
        if self.event.unit!=Unit::Bytes{return None;}
        self.unit_rate(now)
    }
    fn unit_rate(&self,now:Instant)->Option<f64>{
        if now.saturating_duration_since(self.updated)>Duration::from_secs(10){return None;}
        let elapsed=self.updated.saturating_duration_since(self.first).as_secs_f64();
        let delta=self.event.done.checked_sub(self.initial)?;
        if elapsed<2.0||delta==0{return None;}
        Some(delta as f64/elapsed)
    }
    pub fn remaining(&self,now:Instant)->Option<Duration>{
        let left=self.event.total?.checked_sub(self.event.done)?;
        if left==0{return None;}
        let seconds=left as f64/self.unit_rate(now)?;
        if !seconds.is_finite()||seconds>365.0*86400.0{return None;}
        Some(Duration::from_secs_f64(seconds))
    }
}
/// Shared display fraction for measured stages, including recording sectors.
/// Invalid counters are not evidence of completion.
pub fn display_fraction(done:u64,total:u64)->Option<f32>{
    if total==0||done>total{return None;}
    let fraction=(done as f64/total as f64) as f32;
    Some(if done<total{fraction.min(0.999_499_9)}else{1.0})
}
/// Local telemetry summary; not evidence of successful verification.
#[derive(Debug,Clone)]
pub struct PassSample{pub event:Event,pub elapsed:Duration,started:Instant}
pub fn record_pass(samples:&mut Vec<PassSample>,event:Event,now:Instant){
    if event.total.is_some_and(|total|event.done>total)||samples.last().is_some_and(|last|now<last.started+last.elapsed){return;}
    if let Some(last)=samples.last_mut(){
        if last.event.stage==event.stage&&last.event.total==event.total&&last.event.unit==event.unit&&event.done>=last.event.done{
            last.event=event;last.elapsed=now.saturating_duration_since(last.started);return;
        }
    }
    begin_pass(samples,event,now);
}
/// Start a distinct measurement after an explicit interruption, even when
/// the next event has the same label, total and nondecreasing count.
pub fn begin_pass(samples:&mut Vec<PassSample>,event:Event,now:Instant){
    if event.total.is_some_and(|total|event.done>total)||samples.last().is_some_and(|last|now<last.started+last.elapsed){return;}
    samples.push(PassSample{event,elapsed:Duration::ZERO,started:now});
}
// The optional telemetry line parser accepts exactly two nonnegative integers.
// It does not participate in the helper's exit-status or verification checks.
pub fn counts(line:&str,prefix:&str)->Option<(u64,u64)>{
    let mut fields=line.trim().strip_prefix(prefix)?.split_ascii_whitespace();
    let done=fields.next()?.parse::<u64>().ok()?;
    let total=fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some()||total==0||done>total{return None;}
    Some((done,total))
}
#[cfg(windows)]
pub(crate) fn run_helper(command:&mut std::process::Command,prefix:&str,name:&'static str,unit:Unit)->anyhow::Result<(std::process::ExitStatus,Vec<u8>)>{
    use anyhow::Context;
    use std::{io::{BufRead,BufReader,Read},process::Stdio};
    let mut child=command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stderr=child.stderr.take().context("Missing helper diagnostics")?;
    let drain=std::thread::spawn(move||{let mut data=Vec::new();let result=BufReader::new(stderr).read_to_end(&mut data);(result,data)});
    let stdout=child.stdout.take().context("Missing helper stdout")?;
    let mut last=None;
    // Drain stdout until EOF. Malformed telemetry is ignored; helper exit
    // status and existing independent content verification remain decisive.
    for line in BufReader::new(stdout).split(b'\n'){
        let Ok(line)=line else{break;};
        let Ok(line)=std::str::from_utf8(&line) else{continue;};
        if let Some((done,total))=counts(line,prefix){
            if last.is_none_or(|(old,n)|total==n&&done>=old){
                last=Some((done,total));report(name,done,Some(total),unit);
            }
        }
    }
    let status=child.wait()?;
    let (read_result,stderr)=drain.join().map_err(|_|anyhow::anyhow!("Helper diagnostics worker failed"))?;
    read_result?;
    Ok((status,stderr))
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn stale_telemetry_cannot_rewind_measurements(){
        let t=Instant::now();
        let at=|seconds|t+Duration::from_secs(seconds);
        let e=|done|Event{stage:"scan",done,total:Some(100),unit:Unit::Bytes};
        let mut snap=Snapshot::new(e(0),t);
        snap.observe(e(20),at(2));
        snap.observe(e(20),at(4));
        snap.observe(e(90),at(3));
        snap.observe(Event{stage:"other",..e(0)},at(1));
        assert_eq!(snap.event,e(20));
        assert_eq!(snap.byte_rate(at(4)),Some(10.0));
        snap.observe(e(50),at(5));
        assert_eq!(snap.byte_rate(at(5)),Some(10.0));
        let mut samples=Vec::new();
        record_pass(&mut samples,e(0),t);
        record_pass(&mut samples,e(20),at(4));
        record_pass(&mut samples,e(90),at(3));
        begin_pass(&mut samples,e(0),at(2));
        assert_eq!(samples.len(),1);
        assert_eq!(samples[0].event,e(20));
        assert_eq!(samples[0].elapsed,Duration::from_secs(4));
        begin_pass(&mut samples,e(20),at(4));
        record_pass(&mut samples,e(50),at(5));
        assert_eq!(samples.len(),2);
        assert_eq!(samples[1].elapsed,Duration::from_secs(1));
    }
    #[test]fn read_only_io_boundary_preserves_cancel_over_success_and_error(){
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        for fail in [false,true]{
            let flag=Arc::new(AtomicBool::new(false));
            let result=cancellable(flag.clone(),||io_boundary(||{
                flag.store(true,Ordering::Relaxed);
                if fail{Err(std::io::Error::from(std::io::ErrorKind::NotFound))}else{Ok(7)}
            }));
            assert!(result.unwrap_err().to_string().contains("cancelled"));
            let mut invoked=false;
            assert!(cancellable(flag,||io_boundary(||{invoked=true;Ok(7)})).is_err());
            assert!(!invoked);
        }
        assert_eq!(io_boundary(||Ok(7)).unwrap().unwrap(),7);
        assert_eq!(io_boundary::<()>(||Err(std::io::ErrorKind::NotFound.into())).unwrap().unwrap_err().kind(),std::io::ErrorKind::NotFound);
    }
    #[cfg(windows)]
    #[test]fn native_scope_suspends_outer_and_disarmed_watchers(){native_io::isolation_regression();}
    #[cfg(windows)]
    #[test]fn armed_synchronous_native_read_cancels_without_closing_fixture(){
        use std::{ffi::c_void,fs::{File,OpenOptions},io,os::windows::io::{AsRawHandle,FromRawHandle},ptr::{null,null_mut},sync::{Arc,atomic::{AtomicBool,Ordering},mpsc}};
        #[link(name="kernel32")]
        extern "system"{
            fn CreateNamedPipeW(name:*const u16,mode:u32,pipe_mode:u32,max_instances:u32,out_size:u32,in_size:u32,timeout:u32,attributes:*const c_void)->*mut c_void;
            fn ConnectNamedPipe(pipe:*mut c_void,overlapped:*mut c_void)->i32;
            fn ReadFile(file:*mut c_void,buffer:*mut c_void,len:u32,read:*mut u32,overlapped:*mut c_void)->i32;
        }
        let name=format!(r"\\.\pipe\das-sync-cancel-{}",std::process::id());
        let wide=name.encode_utf16().chain(std::iter::once(0)).collect::<Vec<_>>();
        let raw=unsafe{CreateNamedPipeW(wide.as_ptr(),2,0,1,4096,4096,0,null())};
        assert_ne!(raw as isize,-1);let server=unsafe{File::from_raw_handle(raw)};
        let client=OpenOptions::new().read(true).open(&name).unwrap();
        if unsafe{ConnectNamedPipe(server.as_raw_handle(),null_mut())}==0{assert_eq!(io::Error::last_os_error().raw_os_error(),Some(535));}
        let flag=Arc::new(AtomicBool::new(false));let cancel=flag.clone();
        let (entered,entry)=mpsc::channel();let (done,wait)=mpsc::channel();
        let fixture=std::thread::spawn(move||{
            entry.recv_timeout(Duration::from_secs(5)).unwrap();
            std::thread::sleep(Duration::from_millis(250));let at=Instant::now();
            cancel.store(true,Ordering::Relaxed);
            let returned=wait.recv_timeout(Duration::from_secs(5)).is_ok();
            drop(server);(returned,at.elapsed())
        });
        let mut error=None;let mut buf=[0u8;64];
        let (result,successful)=cancellable(flag,||{
            let result=io_boundary(||{
                entered.send(()).unwrap();let mut n=0;
                if unsafe{ReadFile(client.as_raw_handle(),buf.as_mut_ptr().cast(),64,&mut n,null_mut())}==0{
                    let e=io::Error::last_os_error();error=e.raw_os_error();Err(e)
                }else{Ok(n)}
            });
            (result,native_io::successful())
        });
        let _=done.send(());let (returned,elapsed)=fixture.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(error,Some(995));assert!(successful>0);assert!(returned);
        println!("NATIVE_SYNC_READ_CANCEL_MEASUREMENT elapsed_ms={} native_aborted=true",elapsed.as_millis());
    }
    #[test]fn estimates_are_stage_specific_and_expire(){
        let now=Instant::now();
        let event=Event{stage:"Copy",done:0,total:Some(1000),unit:Unit::Bytes};
        let mut s=Snapshot::new(event,now);
        assert!(s.remaining(now).is_none());
        s.observe(Event{done:250,..event},now+Duration::from_secs(5));
        assert_eq!(s.remaining(now+Duration::from_secs(5)),Some(Duration::from_secs(15)));
        assert_eq!(s.fraction(),Some(0.25));
        assert!(s.remaining(now+Duration::from_secs(16)).is_none());
        s.observe(Event{stage:"Verify",done:0,..event},now+Duration::from_secs(17));
        assert!(s.remaining(now+Duration::from_secs(17)).is_none());
        s.observe(Event{stage:"Files",done:1,total:Some(2),unit:Unit::Files},now+Duration::from_secs(18));
        assert!(s.remaining(now+Duration::from_secs(20)).is_none());
    }
    #[test]fn malformed_observation_preserves_valid_measurement(){
        let now=Instant::now();
        let event=Event{stage:"Copy",done:0,total:Some(1000),unit:Unit::Bytes};
        let mut meter=Snapshot::new(event,now);
        meter.observe(Event{done:250,..event},now+Duration::from_secs(5));
        meter.observe(Event{done:1001,..event},now+Duration::from_secs(6));
        assert_eq!(meter.event.done,250);
        assert_eq!(meter.remaining(now+Duration::from_secs(6)),Some(Duration::from_secs(15)));
        meter.observe(Event{done:500,..event},now+Duration::from_secs(10));
        assert_eq!(meter.remaining(now+Duration::from_secs(10)),Some(Duration::from_secs(10)));
    }
    #[test]fn shared_display_fraction_rejects_invalid_counters(){
        assert_eq!(display_fraction(0,0),None);
        assert_eq!(display_fraction(101,100),None);
        assert_eq!(display_fraction(0,100),Some(0.0));
        assert_eq!(display_fraction(100,100),Some(1.0));
        for total in [100_000,25_000_000,u64::MAX]{
            assert_ne!(format!("{:.1}",display_fraction(total-1,total).unwrap()*100.0),"100.0");
        }
        let now=Instant::now();
        let meter=Snapshot::new(Event{stage:"Invalid",done:101,total:Some(100),unit:Unit::Bytes},now);
        assert_eq!(meter.fraction(),None);
        assert_eq!(meter.remaining(now),None);
    }
    #[test]fn incomplete_progress_never_rounds_to_displayed_completion(){
        let now=Instant::now();
        for unit in [Unit::Bytes,Unit::Files]{
            for total in [100_000_u64,50_000_000_000,u64::MAX]{
                let event=Event{stage:"Fixture",done:total-1,total:Some(total),unit};
                let mut meter=Snapshot::new(event,now);
                let fraction=meter.fraction().unwrap();
                assert!(fraction<1.0);
                assert_ne!(format!("{:.1}",fraction*100.0),"100.0");
                meter.observe(Event{done:total,..event},now+Duration::from_secs(1));
                assert_eq!(meter.fraction(),Some(1.0));
            }
        }
    }
    #[test]fn file_count_eta_uses_file_rate_without_claiming_byte_throughput(){
        let now=Instant::now();
        let e=Event{stage:"Scan",done:0,total:Some(100),unit:Unit::Files};
        let mut s=Snapshot::new(e,now);
        assert!(s.remaining(now).is_none());
        s.observe(Event{done:10,..e},now+Duration::from_secs(1));
        assert!(s.remaining(now+Duration::from_secs(1)).is_none());
        s.observe(Event{done:25,..e},now+Duration::from_secs(5));
        assert_eq!(s.remaining(now+Duration::from_secs(5)),Some(Duration::from_secs(15)));
        assert!(s.byte_rate(now+Duration::from_secs(5)).is_none());
        assert!(s.remaining(now+Duration::from_secs(16)).is_none());
        s.observe(Event{done:100,..e},now+Duration::from_secs(17));
        assert!(s.remaining(now+Duration::from_secs(17)).is_none());
        s.observe(Event{done:0,total:None,..e},now+Duration::from_secs(18));
        s.observe(Event{done:10,total:None,..e},now+Duration::from_secs(23));
        assert!(s.remaining(now+Duration::from_secs(23)).is_none());
        s.observe(Event{stage:"Verify",done:0,unit:Unit::Bytes,..e},now+Duration::from_secs(24));
        assert!(s.remaining(now+Duration::from_secs(24)).is_none());
    }
    #[test]fn malformed_pass_samples_preserve_valid_history(){
        let start=Instant::now();let mut samples=Vec::new();
        let e=Event{stage:"source",done:0,total:Some(100),unit:Unit::Bytes};
        let invalid=Event{done:101,..e};
        begin_pass(&mut samples,invalid,start);
        assert!(samples.is_empty());
        record_pass(&mut samples,e,start);
        record_pass(&mut samples,Event{done:25,..e},start+Duration::from_secs(2));
        record_pass(&mut samples,invalid,start+Duration::from_secs(3));
        begin_pass(&mut samples,invalid,start+Duration::from_secs(4));
        assert_eq!(samples.len(),1);
        assert_eq!(samples[0].event.done,25);
        assert_eq!(samples[0].elapsed,Duration::from_secs(2));
        record_pass(&mut samples,Event{done:100,..e},start+Duration::from_secs(5));
        assert_eq!(samples.len(),1);
        assert_eq!(samples[0].elapsed,Duration::from_secs(5));
        begin_pass(&mut samples,e,start+Duration::from_secs(6));
        assert_eq!(samples.len(),2);
    }
    #[test]fn pass_samples_keep_repeated_reads_separate(){
        let start=Instant::now();let mut samples=Vec::new();
        let e=Event{stage:"source",done:0,total:Some(1024),unit:Unit::Bytes};
        record_pass(&mut samples,e,start);
        record_pass(&mut samples,Event{done:1024,..e},start+Duration::from_secs(2));
        record_pass(&mut samples,e,start+Duration::from_secs(3));
        record_pass(&mut samples,Event{done:512,..e},start+Duration::from_secs(4));
        assert_eq!(samples.len(),2);assert_eq!(samples[0].elapsed,Duration::from_secs(2));assert_eq!(samples[1].event.done,512);
    }
    #[test]fn telemetry_is_bounded_and_scoped(){
        assert_eq!(counts("P 20 100","P "),Some((20,100)));
        for line in ["P -1 100","P 101 100","P 0 0","P 1 2 3","X 1 2"]{assert!(counts(line,"P ").is_none());}
        let events=std::rc::Rc::new(RefCell::new(Vec::new()));let sink=events.clone();
        scoped(move|e|sink.borrow_mut().push(e),||{
            report("fixture",1,Some(2),Unit::Files);
            report("fixture",3,Some(2),Unit::Files);
            std::thread::spawn(||stage("other thread")).join().unwrap();
        });
        stage("outside");assert_eq!(events.borrow().len(),1);
    }
}
