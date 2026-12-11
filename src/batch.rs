//! Explicitly authorized independent recorder jobs; no automatic retry.
use anyhow::{bail,Result};
use serde::{Deserialize,Serialize};
use std::{path::{Path,PathBuf},collections::HashSet};
use crate::optical::{BurnReceipt,BurnStage};
#[derive(Debug,Clone,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request{pub recorder:String,pub image:PathBuf,pub manifest:PathBuf,pub sha256:String}
/// Populate an assignment from a managed image without reading its payload.
/// A matching current plan is mandatory; live history and media checks
/// remain part of preview and execution. Recorder selection remains explicit.
pub fn managed_request(image:&Path,plan:&crate::Plan)->Result<Request>{
    let (receipt,path)=crate::progress::native_read_boundary(||crate::image::load_managed_image(image))??
        .ok_or_else(||anyhow::anyhow!("Image has no managed manifest and receipt"))?;
    let manifest=read_association_manifest(&path)?;
    crate::image::check_planned_manifest(plan,&manifest)?;
    finish_managed_request(receipt,path,&manifest)
}
fn read_association_manifest(path:&Path)->Result<crate::image::PreparedDisc>{
    crate::progress::native_read_boundary(||->Result<_>{
        Ok(serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))?)
    })?
}
fn finish_managed_request(receipt:crate::image::ImageReceipt,path:PathBuf,manifest:&crate::image::PreparedDisc)->Result<Request>{
    crate::progress::native_read_boundary(||crate::image::assignment_receipt(manifest,&receipt.output,&receipt.sha256))??
        .ok_or_else(||anyhow::anyhow!("Managed image metadata disappeared"))?;
    Ok(Request{recorder:String::new(),image:receipt.output,manifest:path,sha256:receipt.sha256})
}
// A validated saved plan has unique disc numbers. Match the specific disc,
// not a linear scan of the entire plan for each registered image.
fn request_for_disc(receipt:crate::image::ImageReceipt,path:PathBuf,disc:&crate::Disc,reserve:u64)->Result<Request>{
    let manifest=read_association_manifest(&path)?;
    crate::image::validate_manifest(&manifest)?;
    if receipt.number!=disc.number||!crate::image::matches_planned_disc(disc,reserve,&manifest){bail!("Preparation manifest does not match the saved project disc");}
    finish_managed_request(receipt,path,&manifest)
}
/// Resolve one pending saved-plan disc from its project-owned image
/// references. Ambiguity requires explicit selection, never a guess.
pub fn project_disc_request(project:&crate::project::Project,number:usize)->Result<Request>{
    crate::progress::checkpoint()?;
    project.validate()?;
    let plan=project.plan.as_ref().ok_or_else(||anyhow::anyhow!("Saved project has no plan"))?;
    let d=plan.discs.iter().find(|d|d.number==number).ok_or_else(||anyhow::anyhow!("Disc not in saved plan"))?;
    let link=project.recording_history.as_ref().ok_or_else(||anyhow::anyhow!("Saved project has no linked journal"))?;
    let history=link.snapshot()?;
    crate::progress::checkpoint()?;
    if !crate::jobs::planned_status(d,plan.reserve,&history.records,false).pending(){bail!("Disc has recording history; inspect journal");}
    let mut matches=Vec::new();
    for path in &project.prepared_images{
        crate::progress::checkpoint()?;
        let found=crate::progress::native_read_boundary(||crate::image::load_managed_image(path))?;
        if let Ok(Some((receipt,manifest_path)))=found{
            if receipt.number==number&&receipt.label==d.label{
                let request=request_for_disc(receipt,manifest_path,d,plan.reserve);
                crate::progress::checkpoint()?;
                if let Ok(request)=request{matches.push(request);}
            }
        }
    }
    crate::progress::checkpoint()?;
    if matches.len()!=1{bail!("Expected one matching prepared project image, found {}; prepare/recover the image or choose it explicitly",matches.len());}
    Ok(matches.remove(0))
}
#[derive(Debug,Clone)]
pub struct ReadyDisc{pub number:usize,pub label:String,pub files:usize,pub status:String,pub request:Option<Request>}
#[derive(Debug)]
pub struct Readiness{pub discs:Vec<ReadyDisc>,pub unavailable_images:usize}
/// Inspect saved references once per refresh, never once per rendered frame.
/// "Ready" means metadata matches, not a freshly verified image or blank medium.
pub fn project_readiness(project:&crate::project::Project)->Result<Readiness>{
    crate::progress::checkpoint()?;
    project.validate()?;
    let plan=project.plan.as_ref().ok_or_else(||anyhow::anyhow!("Saved project has no plan"))?;
    let history=project.recording_history.as_ref().ok_or_else(||anyhow::anyhow!("Saved project has no linked journal"))?.snapshot()?;
    crate::progress::checkpoint()?;
    let planned:std::collections::HashMap<_,_>=plan.discs.iter().map(|d|(d.number,d)).collect();
    let mut by_disc:std::collections::HashMap<usize,Vec<Request>>=Default::default();
    let mut unavailable_images=0;
    for path in &project.prepared_images{
        crate::progress::checkpoint()?;
        let found=(||->Result<(usize,Request)>{
            let (receipt,manifest_path)=crate::progress::native_read_boundary(||crate::image::load_managed_image(path))??
                .ok_or_else(||anyhow::anyhow!("Missing managed metadata"))?;
            let number=receipt.number;
            let disc=planned.get(&number).ok_or_else(||anyhow::anyhow!("Disc not in saved plan"))?;
            Ok((number,request_for_disc(receipt,manifest_path,disc,plan.reserve)?))
        })();
        // Never turn cancellation into an unavailable-image warning.
        crate::progress::checkpoint()?;
        match found{Ok((n,r))=>by_disc.entry(n).or_default().push(r),Err(_)=>unavailable_images+=1}
    }
    let mut discs=Vec::new();
    for d in &plan.discs{
        crate::progress::checkpoint()?;
        let history_state=crate::jobs::planned_status(d,plan.reserve,&history.records,false);
        let mut matches=by_disc.remove(&d.number).unwrap_or_default();
        let (status,request)=if !history_state.pending(){(history_state.label().to_owned(),None)}
            else if d.files.is_empty(){("Empty disc - inspect plan".into(),None)}
            else if matches.len()==1{("Ready - saved metadata matches".into(),matches.pop())}
            else if matches.len()>1{("Attention - multiple matching images".into(),None)}
            else{("Pending - prepare or recover image".into(),None)};
        discs.push(ReadyDisc{number:d.number,label:d.label.clone(),files:d.files.len(),status,request});
    }
    crate::progress::checkpoint()?;
    Ok(Readiness{discs,unavailable_images})
}
#[derive(Debug,Serialize)]
pub struct Outcome{pub recorder:String,pub receipt:Option<BurnReceipt>,pub error:Option<String>}
pub fn validate(requests:&[Request],confirmation:&str)->Result<()>{
    if requests.is_empty()||requests.len()>16{bail!("Batch must contain 1 to 16 explicitly selected recorders");}
    let mut ids=HashSet::new();
    for r in requests{
        crate::optical::validate_authorization(&r.recorder,&r.sha256,confirmation)?;
        if !ids.insert(r.recorder.to_lowercase()){bail!("Duplicate recorder in batch");}
    }
    Ok(())
}
fn run_workers<F>(requests:Vec<Request>,worker:F)->Vec<Outcome>
where F:Fn(Request)->Result<BurnReceipt>+Sync{
    std::thread::scope(|scope|{
        let mut handles=Vec::new();
        for r in requests{
            let id=r.recorder.clone();let worker=&worker;
            match std::thread::Builder::new().spawn_scoped(scope,move||worker(r)){
                Ok(h)=>handles.push((id,Ok(h))),
                Err(e)=>handles.push((id,Err(e))),
            }
        }
        handles.into_iter().map(|(recorder,h)|{
            let result=match h{
                Ok(h)=>h.join().unwrap_or_else(|_|Err(anyhow::anyhow!("Worker panicked; inspect journal and media"))),
                Err(e)=>Err(e.into()),
            };
            match result{
                Ok(receipt)=>Outcome{recorder,receipt:Some(receipt),error:None},
                Err(e)=>Outcome{recorder,receipt:None,error:Some(format!("{e:#}"))},
            }
        }).collect()
    })
}
pub fn execute(requests:Vec<Request>,journal:&Path,confirmation:&str,progress:impl Fn(&str,BurnStage)+Sync)->Result<Vec<Outcome>>{
    execute_inner(requests,journal,None,None,confirmation,progress)
}
pub fn execute_project(requests:Vec<Request>,project:&crate::project::Project,confirmation:&str,progress:impl Fn(&str,BurnStage)+Sync)->Result<Vec<Outcome>>{
    project.validate()?;
    let link=project.recording_history.as_ref().ok_or_else(||anyhow::anyhow!("Saved project requires a linked journal"))?;
    let plan=project.plan.as_ref().ok_or_else(||anyhow::anyhow!("Saved project requires a disc plan"))?;
    execute_inner(requests,&link.path,Some(link),Some(plan),confirmation,progress)
}
fn execute_inner(requests:Vec<Request>,journal:&Path,link:Option<&crate::jobs::Link>,plan:Option<&crate::Plan>,confirmation:&str,progress:impl Fn(&str,BurnStage)+Sync)->Result<Vec<Outcome>>{
    validate(&requests,confirmation)?;
    // Validate all input manifests and paths before launching any worker.
    let journal=journal.canonicalize()?;
    let open=||match link{Some(link)=>link.open(),None=>crate::jobs::Journal::open(&journal)};
    let history=open()?;
    let mut images=HashSet::new();
    let mut prepared:std::collections::HashMap<String,(PathBuf,crate::image::PreparedDisc)>=std::collections::HashMap::new();
    for r in &requests{
        let image=r.image.canonicalize()?;
        if !images.insert(image.to_string_lossy().to_lowercase()){bail!("Use distinct image paths for simultaneous jobs");}
        let manifest:crate::image::PreparedDisc=serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(&r.manifest)?))?;
        if let Some(p)=plan{crate::image::check_planned_manifest(p,&manifest)?;}
        history.check_overlap(&manifest)?;
        for (_,prior) in prepared.values(){
            if let Some(path)=crate::jobs::overlap(prior,&manifest){bail!("Duplicate file across batch assignments: {path}");}
            if prior.number==manifest.number||prior.label.eq_ignore_ascii_case(&manifest.label){bail!("Duplicate disc number or label across batch assignments");}
        }
        prepared.insert(r.recorder.clone(),(image,manifest));
    }
    drop(history);
    let settings=crate::storage::current();
    Ok(run_workers(requests,|r|crate::storage::scoped(settings.clone(),||{
        let (image,manifest)=&prepared[&r.recorder];
        let j=open()?;
        std::thread::scope(|scope|{
            let (tx,rx)=std::sync::mpsc::channel();
            let id=&r.recorder;let forward=&progress;
            let relay=scope.spawn(move||{for stage in rx{forward(id,stage);}});
            let event_tx=tx.clone();
            let result=crate::progress::scoped(move|event|{let _=event_tx.send(BurnStage::Activity(event));},||{
                crate::optical::burn_logged_with_progress(&j,manifest,image,&r.recorder,&r.sha256,confirmation,&mut |stage|{let _=tx.send(stage);})
            });
            drop(tx);
            relay.join().map_err(|_|anyhow::anyhow!("Progress relay failed; inspect journal before retrying"))?;
            result
        })
    })))
}
#[cfg(test)]
mod tests{
    use super::*;
    fn request(id:&str)->Request{Request{recorder:id.into(),image:"image.iso".into(),manifest:"manifest.json".into(),sha256:"a".repeat(64)}}
    // Synthetic metadata only: these files are deliberately not burnable images.
    fn association_fixture(root:&Path,name:&str,manifest:&crate::image::PreparedDisc)->PathBuf{
        let image=root.join(format!("{name}.iso"));
        std::fs::write(&image,vec![0u8;2048]).unwrap();
        let image=image.canonicalize().unwrap();
        let sidecar=crate::file_kind::Kind::Manifest.normalize(&image).unwrap();
        let mut record=serde_json::to_value(manifest).unwrap();
        record["managed_image_version"]=serde_json::json!(1);
        record["image_receipt"]=serde_json::json!({"number":manifest.number,"label":manifest.label,"bytes":2048,"sha256":"a".repeat(64),"filesystem":"UDF 2.01","output":image,"verified_files":manifest.files.len()});
        std::fs::write(sidecar,serde_json::to_vec(&record).unwrap()).unwrap();
        image
    }
    #[test]fn indexed_association_refuses_wrong_disc_and_preserves_ambiguity(){
        let t=tempfile::tempdir().unwrap();
        let source=t.path().join("file.bin");std::fs::write(&source,b"abc").unwrap();
        let entry=crate::Entry{source:source.canonicalize().unwrap(),archive:"file.bin".into(),bytes:3,sha256:None};
        let plan=crate::plan_mixed(&[entry],&[100_000_000],0,crate::Strategy::Hybrid).unwrap();
        let disc=&plan.discs[0];
        let manifest=crate::image::prepare(&plan,disc.number).unwrap();
        let first=association_fixture(t.path(),"first",&manifest);
        let second=association_fixture(t.path(),"second",&manifest);
        for path in [&first,&second]{
            let legacy=managed_request(path,&plan).unwrap();
            let (receipt,sidecar)=crate::image::load_managed_image(path).unwrap().unwrap();
            let direct=request_for_disc(receipt,sidecar,disc,plan.reserve).unwrap();
            assert_eq!(serde_json::to_value(legacy).unwrap(),serde_json::to_value(direct).unwrap());
        }
        let mut wrong=disc.clone();wrong.number+=1;
        let (receipt,sidecar)=crate::image::load_managed_image(&first).unwrap().unwrap();
        assert!(request_for_disc(receipt,sidecar,&wrong,plan.reserve).is_err());
        let mut p=crate::project::Project::default();
        let project_path=t.path().join("archive.json.das");
        crate::project::create_managed(&project_path,&p).unwrap();
        p=crate::project::load(&project_path).unwrap();
        p.capacities=vec![100_000_000];p.reserve=plan.reserve;p.strategy=plan.strategy;
        p.plan=Some(plan);p.prepared_images=vec![first.clone()];
        p.validate().unwrap();
        let one=project_readiness(&p).unwrap();
        assert_eq!(one.discs.len(),1);assert!(one.discs[0].request.is_some());
        assert_eq!(project_disc_request(&p,1).unwrap().image,first);
        p.prepared_images.push(second);
        let ambiguous=project_readiness(&p).unwrap();
        assert!(ambiguous.discs[0].request.is_none());
        assert!(ambiguous.discs[0].status.contains("multiple matching"));
        assert!(project_disc_request(&p,1).unwrap_err().to_string().contains("found 2"));
    }
    #[test]fn indexed_disc_lookup_scalability(){
        let entry=crate::Entry{source:"fixture.bin".into(),archive:"fixture.bin".into(),bytes:1,sha256:None};
        let plan=crate::plan_mixed(&[entry],&[100_000_000],0,crate::Strategy::Hybrid).unwrap();
        let mut discs=Vec::with_capacity(44_000);
        for number in 1..=44_000{let mut d=plan.discs[0].clone();d.number=number;discs.push(d);}
        let start=std::time::Instant::now();
        let index:std::collections::HashMap<_,_>=discs.iter().map(|d|(d.number,d)).collect();
        for number in (1..=44_000).rev(){assert_eq!(index.get(&number).unwrap().number,number);}
        assert!(index.get(&44_001).is_none());
        println!("INDEXED_DISC_LOOKUP_MEASUREMENT discs=44000 lookups=44001 elapsed_us={}",start.elapsed().as_micros());
    }
    #[test]fn readiness_and_disc_assignment_preserve_cancellation(){
        let p=crate::project::Project::default();
        let flag=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        crate::progress::cancellable(flag,||{
            assert!(project_readiness(&p).unwrap_err().to_string().contains("cancelled"));
            assert!(project_disc_request(&p,1).unwrap_err().to_string().contains("cancelled"));
        });
    }
    #[test]fn rejects_duplicates_and_missing_confirmation(){
        assert!(validate(&[request("A"),request("a")],"WRITE-ONCE").is_err());
        assert!(validate(&[request("A")],"yes").is_err());
        assert!(validate(&[],"WRITE-ONCE").is_err());
    }
    #[test]fn independent_workers_and_failure_isolation(){
        let barrier=std::sync::Barrier::new(2);
        let outcomes=run_workers(vec![request("A"),request("B")],|r|{
            barrier.wait();
            if r.recorder=="A"{bail!("simulated failure");}
            Ok(BurnReceipt{recorder_id:r.recorder,image_sha256:r.sha256,image_bytes:2048,status:"written_unverified".into()})
        });
        assert_eq!(outcomes.len(),2);
        assert!(outcomes[0].error.is_some());
        assert!(outcomes[1].receipt.is_some());
    }
}
