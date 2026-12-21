//! Project-rooted Luau module source supporting `@project` and sandboxed relative `require("./...")`.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use ruau_source::{ModuleId, SourceError, SourceResult, SyncSourceProvider};

const LOCAL_PREFIX: &str = "@local/";
const MAX_LOCAL_MODULE_BYTES: u64 = 1024 * 1024;

/// Module source for `malm.luau` that serves `@project` from memory and resolves
/// relative `./...` imports to `.luau` files strictly within the project root.
pub(crate) struct ProjectSource {
    project_source: Vec<u8>,
    root_dir: Option<PathBuf>,
}

impl ProjectSource {
    pub(crate) fn new(source: &str, filename: &str) -> Self {
        let root_dir = Path::new(filename)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|p| fs::canonicalize(p).ok());
        Self {
            project_source: source.as_bytes().to_vec(),
            root_dir,
        }
    }

    fn resolve_local_file(&self, base_dir: &Path, rel_req: &str) -> Option<PathBuf> {
        let root = self.root_dir.as_ref()?;
        let raw_target = base_dir.join(rel_req);
        let candidates: Vec<PathBuf> = if raw_target.extension().is_some_and(|e| e == "luau") {
            vec![raw_target]
        } else {
            let mut os = raw_target.as_os_str().to_os_string();
            os.push(".luau");
            vec![PathBuf::from(os), raw_target.join("init.luau")]
        };

        for candidate in candidates {
            if let Ok(canon) = fs::canonicalize(&candidate)
                && canon.is_file()
                && canon.starts_with(root)
            {
                return Some(canon);
            }
        }
        None
    }

    fn base_dir_for(&self, requester: Option<&ModuleId>) -> Option<PathBuf> {
        let root = self.root_dir.as_ref()?;
        if let Some(req_id) = requester
            && let Ok(req_str) = std::str::from_utf8(req_id.as_bytes())
            && let Some(rel) = req_str.strip_prefix(LOCAL_PREFIX)
            && let Some(parent) = root.join(rel).parent()
        {
            return Some(parent.to_path_buf());
        }
        Some(root.clone())
    }
}

impl SyncSourceProvider for ProjectSource {
    fn resolve_sync(&self, requester: Option<&ModuleId>, request: &[u8]) -> SourceResult<ModuleId> {
        if request == b"@project" {
            return Ok(ModuleId::new("@project"));
        }

        if let Ok(req_str) = std::str::from_utf8(request)
            && (req_str.starts_with("./") || req_str.starts_with("../"))
            && let Some(root) = self.root_dir.as_ref()
            && let Some(base_dir) = self.base_dir_for(requester)
            && let Some(canon) = self.resolve_local_file(&base_dir, req_str)
            && let Ok(rel) = canon.strip_prefix(root)
        {
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            return Ok(ModuleId::new(format!("{LOCAL_PREFIX}{rel_posix}")));
        }

        Err(SourceError::MissingModule {
            id: ModuleId::new(String::from_utf8_lossy(request).into_owned()),
        })
    }

    fn read_sync(&self, id: &ModuleId) -> SourceResult<Vec<u8>> {
        if id.as_bytes() == b"@project" {
            return Ok(self.project_source.clone());
        }

        if let Some(root) = self.root_dir.as_ref()
            && let Ok(id_str) = std::str::from_utf8(id.as_bytes())
            && let Some(rel) = id_str.strip_prefix(LOCAL_PREFIX)
            && let Ok(canon) = fs::canonicalize(root.join(rel))
            && canon.starts_with(root)
            && let Ok(file) = fs::File::open(&canon)
            && file.metadata().is_ok_and(|meta| meta.is_file())
        {
            let mut buf = Vec::new();
            if file
                .take(MAX_LOCAL_MODULE_BYTES + 1)
                .read_to_end(&mut buf)
                .is_ok()
                && u64::try_from(buf.len()).is_ok_and(|n| n <= MAX_LOCAL_MODULE_BYTES)
            {
                return Ok(buf);
            }
        }

        Err(SourceError::MissingModule { id: id.clone() })
    }
}
