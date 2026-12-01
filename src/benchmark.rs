//! Explicit, temporary synthetic benchmark. No user sources or physical media.
use anyhow::{bail,Result};
use serde::Serialize;
use std::{io::Write,time::Instant,cell::RefCell,rc::Rc};
#[derive(Debug,Serialize)]
pub struct Measurement{pub stage:String,pub completed:u64,pub total:Option<u64>,pub unit:String,pub elapsed_ms:u128}
#[derive(Debug,Serialize)]
pub struct Report{pub payload_bytes:u64,pub iso_bytes:u64,pub elapsed_ms:u128,pub stages:Vec<Measurement>,pub note:String}
pub fn run(mib:u64)->Result<Report>{
    if !(1..=256).contains(&mib){bail!("Synthetic payload must be 1 to 256 MiB");}
    let tmp=crate::storage::helper_temp("das-benchmark-")?;
    let source=tmp.path().join("synthetic.bin");
    let mut f=std::fs::File::create(&source)?;
    let block:Vec<u8>=(0..1024*1024).map(|n|(n%251) as u8).collect();
    for _ in 0..mib{f.write_all(&block)?;}
    f.flush()?;drop(f);
    let bytes=mib*1024*1024;
    let plan=crate::plan(&[crate::Entry{source,archive:"synthetic.bin".into(),bytes,sha256:None}],bytes+64*1024*1024,0,crate::Strategy::Sequential)?;
    let samples=Rc::new(RefCell::new(Vec::new()));let sink=samples.clone();
    let start=Instant::now();
    let (receipt,_)=crate::progress::scoped(move|e|crate::progress::record_pass(&mut sink.borrow_mut(),e,Instant::now()),||crate::image::create_udf_managed(&plan,1,&tmp.path().join("synthetic.iso")))?;
    let stages=samples.borrow().iter().map(|p|Measurement{stage:p.event.stage.into(),completed:p.event.done,total:p.event.total,unit:format!("{:?}",p.event.unit),elapsed_ms:p.elapsed.as_millis()}).collect();
    Ok(Report{payload_bytes:bytes,iso_bytes:receipt.bytes,elapsed_ms:start.elapsed().as_millis(),stages,note:"Synthetic temporary image only; cache and scratch performance affect results. No physical media accessed. Stage durations are first-to-last telemetry intervals.".into()})
}
#[cfg(test)]
mod tests{
    #[test]fn benchmark_bounds(){
        assert!(super::run(0).is_err());assert!(super::run(257).is_err());
    }
    #[cfg(windows)]
    #[test]fn synthetic_benchmark_reports_actual_passes(){
        let r=super::run(1).unwrap();
        assert_eq!(r.payload_bytes,1048576);
        for stage in ["Hashing source files","Staging source files","Verifying mounted image files"]{
            assert!(r.stages.iter().any(|m|m.stage==stage&&m.completed==r.payload_bytes));
        }
        for stage in ["Hashing image before verification","Hashing image after verification"]{
            assert_eq!(r.stages.iter().filter(|m|m.stage==stage&&m.completed==r.iso_bytes).count(),1);
        }
        println!("DAS_SYNTHETIC_BENCHMARK {}",serde_json::to_string(&r).unwrap());
    }
}
