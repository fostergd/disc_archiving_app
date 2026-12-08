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
    let _restore=Restore(CANCEL.with(|s|s.replace(Some(flag))));work()
}
#[cfg(windows)]
pub(crate) fn cancellation_active()->bool{CANCEL.with(|s|s.borrow().is_some())}
pub fn checkpoint()->anyhow::Result<()>{
    if CANCEL.with(|s|s.borrow().as_ref().is_some_and(|f|f.load(std::sync::atomic::Ordering::Relaxed))){anyhow::bail!("Media review cancelled");}Ok(())
}
// Observe cancellation before and immediately after a synchronous native
// read-only I/O call. This cannot interrupt an in-flight open/metadata call.
// Keep the original I/O error for callers that distinguish missing/unsafe paths.
pub(crate) fn io_boundary<T>(operation:impl FnOnce()->std::io::Result<T>)->anyhow::Result<std::io::Result<T>>{
    checkpoint()?;
    let result=operation();
    checkpoint()?;
    Ok(result)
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
}
impl Snapshot{
    pub fn new(event:Event,now:Instant)->Self{Self{event,first:now,initial:event.done,updated:now}}
    pub fn observe(&mut self,event:Event,now:Instant){
        if self.event.stage!=event.stage||self.event.total!=event.total||self.event.unit!=event.unit||event.done<self.event.done{
            *self=Self::new(event,now);
        }else if event.done>self.event.done{
            self.event=event;self.updated=now;
        }
    }
    pub fn fraction(&self)->Option<f32>{
        let total=self.event.total.filter(|&n|n>0)?;
        Some((self.event.done as f64/total as f64).clamp(0.0,1.0) as f32)
    }
    pub fn byte_rate(&self,now:Instant)->Option<f64>{
        if self.event.unit!=Unit::Bytes||now.saturating_duration_since(self.updated)>Duration::from_secs(10){return None;}
        let elapsed=self.updated.saturating_duration_since(self.first).as_secs_f64();
        let delta=self.event.done.checked_sub(self.initial)?;
        if elapsed<2.0||delta==0{return None;}
        Some(delta as f64/elapsed)
    }
    pub fn remaining(&self,now:Instant)->Option<Duration>{
        let left=self.event.total?.checked_sub(self.event.done)?;
        if left==0{return None;}
        let seconds=left as f64/self.byte_rate(now)?;
        if !seconds.is_finite()||seconds>365.0*86400.0{return None;}
        Some(Duration::from_secs_f64(seconds))
    }
}
/// Local telemetry summary; not evidence of successful verification.
#[derive(Debug,Clone)]
pub struct PassSample{pub event:Event,pub elapsed:Duration,started:Instant}
pub fn record_pass(samples:&mut Vec<PassSample>,event:Event,now:Instant){
    if let Some(last)=samples.last_mut(){
        if last.event.stage==event.stage&&last.event.total==event.total&&last.event.unit==event.unit&&event.done>=last.event.done{
            last.event=event;last.elapsed=now.saturating_duration_since(last.started);return;
        }
    }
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
