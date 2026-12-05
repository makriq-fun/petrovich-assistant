//! Атомарная запись JSON-состояния: временный файл в том же каталоге,
//! fsync, переименование. Запись либо видна целиком, либо её нет вовсе.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::{Error, Result};

/// Записывает `value` в `path` как отформатированный JSON атомарно.
pub fn write_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(value).map_err(|e| Error::Parse(format!("JSON: {e}")))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let result = write_tmp(&tmp, &data).and_then(|()| fs::rename(&tmp, path).map_err(Error::from));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_tmp(tmp: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::File::create(tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct State {
        name: &'static str,
    }

    #[test]
    fn writes_complete_json_and_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(
            &path,
            &State {
                name: "первый"
            },
        )
        .unwrap();
        write_atomic(
            &path,
            &State {
                name: "второй"
            },
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("второй"), "{text}");
        // Временных файлов не осталось.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("state.json.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
