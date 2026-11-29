// First-party artwork is kept as a compact indexed raster. Generate the
// multi-resolution Windows ICO and viewport RGBA without new dependencies.
use std::{env,fs,path::{Path,PathBuf},process::Command};
fn u16le(out:&mut Vec<u8>,v:u16){out.extend(v.to_le_bytes());}
fn u32le(out:&mut Vec<u8>,v:u32){out.extend(v.to_le_bytes());}
fn icon_rgba()->Vec<u8>{
    let mut lines=include_str!("assets/studio-icon.pal").lines();
    let hex=lines.next().expect("Icon palette");
    assert_eq!(hex.len(),192);
    let palette:Vec<_>=(0..96).map(|i|u8::from_str_radix(&hex[2*i..2*i+2],16).unwrap()).collect();
    let rows:Vec<_>=lines.collect();
    assert_eq!(rows.len(),64);
    let mut rgba=Vec::with_capacity(64*64*4);
    for row in rows{
        assert_eq!(row.len(),64);
        for c in row.chars(){
            let i=c.to_digit(32).expect("Icon palette index") as usize*3;
            rgba.extend_from_slice(&palette[i..i+3]);rgba.push(255);
        }
    }
    rgba
}
fn dib(rgba:&[u8],size:usize)->Vec<u8>{
    let mut out=Vec::new();
    u32le(&mut out,40);u32le(&mut out,size as u32);u32le(&mut out,(size*2) as u32);
    u16le(&mut out,1);u16le(&mut out,32);
    for _ in 0..6{u32le(&mut out,0);}
    // Box filter the source for smaller icons. DIBs are bottom-up BGRA.
    for y in (0..size).rev(){
        for x in 0..size{
            let x0=x*64/size;let x1=((x+1)*64/size).max(x0+1);
            let y0=y*64/size;let y1=((y+1)*64/size).max(y0+1);
            let mut sum=[0u32;4];
            for sy in y0..y1{for sx in x0..x1{
                for c in 0..4{sum[c]+=rgba[(sy*64+sx)*4+c] as u32;}
            }}
            let n=((x1-x0)*(y1-y0)) as u32;
            out.extend([ (sum[2]/n) as u8,(sum[1]/n) as u8,(sum[0]/n) as u8,255 ]);
        }
    }
    // 1-bit AND mask, padded to a four-byte stride.
    out.resize(out.len()+size*((size+31)/32)*4,0);
    out
}
fn ico(rgba:&[u8])->Vec<u8>{
    let sizes=[16usize,24,32,48,64];
    let images:Vec<_>=sizes.iter().map(|&size|dib(rgba,size)).collect();
    let mut out=Vec::new();u16le(&mut out,0);u16le(&mut out,1);u16le(&mut out,sizes.len() as u16);
    let mut offset=6+sizes.len()*16;
    for (&size,image) in sizes.iter().zip(&images){
        out.extend([size as u8,size as u8,0,0]);u16le(&mut out,1);u16le(&mut out,32);
        u32le(&mut out,image.len() as u32);u32le(&mut out,offset as u32);offset+=image.len();
    }
    for image in images{out.extend(image);}
    out
}
fn resource_compiler()->PathBuf{
    if let Some(path)=env::var_os("PATH"){
        for dir in env::split_paths(&path){let p=dir.join("rc.exe");if p.is_file(){return p;}}
    }
    for var in ["WindowsSdkVerBinPath","WindowsSdkBinPath"]{
        if let Some(base)=env::var_os(var){
            let p=PathBuf::from(base).join("x64").join("rc.exe");if p.is_file(){return p;}
        }
    }
    if let Some(base)=env::var_os("ProgramFiles(x86)"){
        let dir=PathBuf::from(base).join("Windows Kits").join("10").join("bin");
        if let Ok(entries)=fs::read_dir(dir){
            let mut candidates:Vec<_>=entries.filter_map(Result::ok).map(|e|e.path().join("x64").join("rc.exe")).filter(|p|p.is_file()).collect();
            candidates.sort();if let Some(p)=candidates.pop(){return p;}
        }
    }
    PathBuf::from("rc.exe")
}
fn windows_resource(out:&Path){
    fs::write(out.join("studio.rc"),"1 ICON \"studio.ico\"\r\n").expect("Write resource source");
    let result=Command::new(resource_compiler()).current_dir(out)
        .args(["/nologo","/fo","studio.res","studio.rc"]).output().expect("Windows SDK rc.exe required for studio icon");
    assert!(result.status.success(),"Resource compiler failed: {} {}",String::from_utf8_lossy(&result.stdout),String::from_utf8_lossy(&result.stderr));
    assert!(out.join("studio.res").is_file(),"Resource compiler output missing");
    println!("cargo:rustc-link-arg-bin=disc-archive-studio={}",out.join("studio.res").display());
}
fn main(){
    println!("cargo:rerun-if-changed=assets/studio-icon.pal");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_GUI").is_none(){return;}
    let out=PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let rgba=icon_rgba();
    fs::write(out.join("studio.rgba"),&rgba).expect("Write viewport icon");
    fs::write(out.join("studio.ico"),ico(&rgba)).expect("Write Windows icon");
    if env::var("CARGO_CFG_TARGET_OS").as_deref()==Ok("windows")&&env::var("CARGO_CFG_TARGET_ENV").as_deref()==Ok("msvc"){windows_resource(&out);}
}
