//! Filesystem and path helpers (`ctx.fs.*`, `ctx.path.*`) for `malm.luau` tasks.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ruau_vm::{
    FromLua as _, IntoLuaMulti as _, ModuleBinding, MultiValue, RuntimeError, ScopedValue,
    borrowed_scoped_host_fn,
    module::{Installer, InstallerExt as _},
};

use super::{TaskRuntime, encode_string_list};

pub(super) fn install_fs_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_exists = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_exists",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_exists.resolve_path(&path).exists()),
    );

    let rt_file = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_is_file",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_file.resolve_path(&path).is_file()),
    );

    let rt_dir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_is_dir",
        ModuleBinding::Global,
        move |_scope, path: String| Ok(rt_dir.resolve_path(&path).is_dir()),
    );

    let rt_read = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_read",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_read.resolve_path(&path);
            match fs::read_to_string(&full) {
                Ok(text) => Ok(Some(text)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.read(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_write = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_write",
        ModuleBinding::Global,
        move |_scope, (path, content): (String, String)| {
            let full = rt_write.resolve_path(&path);
            fs::write(&full, content).map_err(|err| {
                RuntimeError::external(format!("fs.write(`{}`): {err}", full.display()))
            })
        },
    );

    let rt_mkdir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_mkdir",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_mkdir.resolve_path(&path);
            fs::create_dir_all(&full).map_err(|err| {
                RuntimeError::external(format!("fs.mkdir(`{}`): {err}", full.display()))
            })
        },
    );

    install_fs_dir_and_copy_fns(builder, rt);
}

fn install_fs_dir_and_copy_fns(builder: &mut dyn Installer, rt: &Arc<TaskRuntime>) {
    let rt_readdir = Arc::clone(rt);
    builder.scoped_function(
        "__malm_fs_read_dir",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(move |scope, args: MultiValue<'_>| {
            let val = args
                .into_vec()
                .into_iter()
                .next()
                .unwrap_or(ScopedValue::Nil);
            let path = String::from_lua(val, scope)?;
            let full = rt_readdir.resolve_path(&path);
            let entries = fs::read_dir(&full).map_err(|err| {
                RuntimeError::external(format!("fs.read_dir(`{}`): {err}", full.display()))
            })?;
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|err| {
                    RuntimeError::external(format!("fs.read_dir(`{}`): {err}", full.display()))
                })?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            encode_string_list(scope, &names)?.into_lua_multi(scope)
        }),
    );

    let rt_remove = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_remove",
        ModuleBinding::Global,
        move |_scope, path: String| {
            let full = rt_remove.resolve_path(&path);
            match fs::remove_file(&full) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.remove(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_rmdir = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_remove_dir",
        ModuleBinding::Global,
        move |_scope, path: String| {
            if path.trim().is_empty() {
                return Err(RuntimeError::external(
                    "fs.remove_dir: path cannot be empty",
                ));
            }
            let full = rt_rmdir.resolve_path(&path);
            let normalized = normalize_lexical_path(&full);
            let is_root = normalized.parent().is_none()
                || fs::canonicalize(&full).is_ok_and(|canon| canon.parent().is_none());
            if is_root {
                return Err(RuntimeError::external(format!(
                    "fs.remove_dir: refusing to remove filesystem root `{}`",
                    full.display()
                )));
            }
            match fs::remove_dir_all(&full) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(RuntimeError::external(format!(
                    "fs.remove_dir(`{}`): {err}",
                    full.display()
                ))),
            }
        },
    );

    let rt_copy = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_copy",
        ModuleBinding::Global,
        move |_scope, (src, dst): (String, String)| {
            let src_full = rt_copy.resolve_path(&src);
            let dst_full = rt_copy.resolve_path(&dst);
            atomic_copy(&src_full, &dst_full).map_err(|err| {
                RuntimeError::external(format!(
                    "fs.copy(`{}`, `{}`): {err}",
                    src_full.display(),
                    dst_full.display()
                ))
            })
        },
    );

    let rt_chmod = Arc::clone(rt);
    builder.scoped_function_fn(
        "__malm_fs_chmod",
        ModuleBinding::Global,
        move |_scope, (path, mode): (String, i64)| {
            let full = rt_chmod.resolve_path(&path);
            chmod_path(&full, mode)
        },
    );
}

pub(super) fn install_path_fns(builder: &mut dyn Installer) {
    builder.scoped_function(
        "__malm_path_join",
        ModuleBinding::Global,
        borrowed_scoped_host_fn(|scope, args: MultiValue<'_>| {
            let mut buf = PathBuf::new();
            for val in args.into_vec() {
                let s = String::from_lua(val, scope)?;
                buf.push(s);
            }
            buf.to_string_lossy().into_owned().into_lua_multi(scope)
        }),
    );

    builder.scoped_function_fn(
        "__malm_path_basename",
        ModuleBinding::Global,
        |_scope, raw: String| {
            Ok(Path::new(&raw)
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned()))
        },
    );

    builder.scoped_function_fn(
        "__malm_path_dirname",
        ModuleBinding::Global,
        |_scope, raw: String| {
            Ok(Path::new(&raw)
                .parent()
                .map_or_default(|p| p.to_string_lossy().into_owned()))
        },
    );
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn atomic_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dst
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{file_name}.malm-tmp.{}", std::process::id()));
    let result = fs::copy(src, &tmp).and_then(|_| fs::rename(&tmp, dst));
    if result.is_err() {
        drop(fs::remove_file(&tmp));
    }
    result
}

#[cfg(unix)]
fn chmod_path(path: &Path, mode: i64) -> Result<(), RuntimeError> {
    use std::os::unix::fs::PermissionsExt as _;
    let bits = u32::try_from(mode)
        .map_err(|_err| RuntimeError::external(format!("invalid file mode: {mode}")))?;
    fs::set_permissions(path, fs::Permissions::from_mode(bits))
        .map_err(|err| RuntimeError::external(format!("fs.chmod(`{}`): {err}", path.display())))
}

#[cfg(not(unix))]
fn chmod_path(_path: &Path, _mode: i64) -> Result<(), RuntimeError> {
    Ok(())
}
