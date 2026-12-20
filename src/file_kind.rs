//! Desktop file identities. Formats remain JSON or SQLite; readers validate
//! contents independently of extension. CLI explicit output paths are unchanged.
use anyhow::{bail,Context,Result};
use std::path::{Path,PathBuf};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Kind{Project,Inventory,Plan,Manifest,Batch,Catalog,Journal}
impl Kind{
    pub const ALL:[Self;7]=[Self::Project,Self::Inventory,Self::Plan,Self::Manifest,Self::Batch,Self::Catalog,Self::Journal];
    pub fn suffix(self)->&'static str{
        match self{Self::Project=>"das",Self::Inventory=>"dai",Self::Plan=>"dap",Self::Manifest=>"dam",Self::Batch=>"dab",Self::Catalog=>"dac",Self::Journal=>"daj"}
    }
    pub fn format(self)->&'static str{match self{Self::Catalog|Self::Journal=>"sqlite",_=>"json"}}
    pub fn normalize(self,path:&Path)->Result<PathBuf>{
        let name=path.file_name().context("Choose a filename")?;
        // Win32 may strip terminal ASCII spaces and dots. Do not turn
        // an ambiguous typed filename into a different archive identity,
        // or allow a foreign type suffix to hide behind those characters.
        if name.as_encoded_bytes().last().is_some_and(|b|matches!(*b,b' '|b'.')){
            bail!("Filename must not end with a space or period");
        }
        let mut stem=Path::new(name);
        while let Some(ext)=stem.extension(){
            if Self::ALL.iter().any(|k|*k!=self&&ext.eq_ignore_ascii_case(k.suffix())){
                bail!("Filename belongs to a different Disc Archive file type");
            }
            if ext.eq_ignore_ascii_case(self.suffix())||ext.eq_ignore_ascii_case(self.format())||
                (self.format()=="sqlite"&&ext.eq_ignore_ascii_case("db")){
                stem=Path::new(stem.file_stem().context("Invalid filename")?);
            }else{break;}
        }
        let mut name=stem.as_os_str().to_os_string();
        if name.is_empty(){bail!("Choose a filename");}
        name.push(format!(".{}.{}",self.format(),self.suffix()));
        Ok(path.with_file_name(name))
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn ambiguous_terminal_characters_cannot_hide_typed_file_identity(){
        for kind in Kind::ALL{
            for other in Kind::ALL{
                for ending in ["."," ",". "," .","..."]{
                    let name=format!("archive.{}.{}{}",other.format(),other.suffix().to_ascii_uppercase(),ending);
                    assert!(kind.normalize(&Path::new("folder").join(&name)).is_err(),"{kind:?}: {name}");
                }
            }
            for name in ["archive.","archive ","archive.v2. "]{
                assert!(kind.normalize(Path::new(name)).is_err(),"{kind:?}: {name}");
            }
            let expected=PathBuf::from(format!("folder/音楽 archive.v2.{}.{}",kind.format(),kind.suffix()));
            assert_eq!(kind.normalize(Path::new("folder/音楽 archive.v2")).unwrap(),expected);
            assert_eq!(kind.normalize(&expected).unwrap(),expected);
        }
    }
    #[test]fn distinct_suffixes_and_normalization(){
        let mut suffixes=std::collections::HashSet::new();
        for kind in Kind::ALL{
            assert!(suffixes.insert(kind.suffix()));
            let expected=PathBuf::from(format!("folder/archive.{}.{}",kind.format(),kind.suffix()));
            for name in ["archive".to_owned(),format!("archive.{}",kind.format()),format!("archive.{}",kind.suffix()),format!("archive.{}.{}",kind.format(),kind.suffix()),format!("archive.{}.{}",kind.suffix(),kind.format())]{
                assert_eq!(kind.normalize(&Path::new("folder").join(name)).unwrap(),expected);
            }
        }
        assert!(Kind::Plan.normalize(Path::new("archive.json.das")).is_err());
        assert_eq!(Kind::Journal.normalize(Path::new("jobs.db")).unwrap(),PathBuf::from("jobs.sqlite.daj"));
        assert_eq!(Kind::Inventory.normalize(Path::new("archive.v2.json")).unwrap(),PathBuf::from("archive.v2.json.dai"));
    }
}
