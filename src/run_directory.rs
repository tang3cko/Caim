use crate::error::{Error, Result};
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;

pub(crate) struct RunDirectory(PathBuf);

impl RunDirectory {
    pub(crate) fn new() -> Result<Self> {
        let root = std::path::absolute(std::env::temp_dir())
            .map_err(|error| Error::io("resolve the temporary directory", error))?;
        let template = CString::new(root.join("caim.XXXXXX").to_string_lossy().into_owned())
            .map_err(|_| Error::Unavailable("the temporary directory's path holds a NUL byte".into()))?;
        let mut bytes = template.into_bytes_with_nul();
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr() as *mut libc::c_char) }.is_null() {
            return Err(Error::os("create the run's temporary directory"));
        }
        bytes.pop();
        Ok(Self(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())))
    }

    pub(crate) fn text(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
