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
