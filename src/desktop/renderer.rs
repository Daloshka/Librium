use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

const KEYS: &[&str] = &[
    "librium-client-v1",
    "librium-device-aliases",
    "librium-export-redact",
    "librium-follow",
    "librium-lang",
    "librium-modes",
    "librium-recent-searches",
    "librium-split",
];
const MAX_FILE: u64 = 12 * 1024 * 1024;
type Preferences = BTreeMap<String, String>;

pub struct Renderer {
    path: PathBuf,
    values: Mutex<Preferences>,
}

impl Renderer {
    pub fn open(data: &Path) -> Result<Self> {
        let path = data.join("renderer.json");
        let values = match fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_FILE {
                    bail!("Renderer settings are too large");
                }
                Ok(serde_json::from_slice(&bytes).context("Invalid renderer settings")?)
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("LIBRIUM_DATA_DIR").is_none() =>
            {
                let previous = super::preferences::legacy_data_dir()
                    .filter(|root| root.join("Local Storage/leveldb/CURRENT").is_file());
                match previous {
                    Some(previous) => match migrate(&previous.join("Local Storage/leveldb")) {
                        Ok(values) => {
                            if !values.is_empty() {
                                persist(&path, &values)?;
                            }
                            Ok(values)
                        }
                        Err(error) => {
                            eprintln!("Librium renderer settings migration: {error:#}");
                            Ok(Preferences::new())
                        }
                    },
                    None => Ok(Preferences::new()),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Preferences::new()),
            Err(error) => Err(anyhow::Error::from(error)),
        }?;
        Ok(Self {
            path,
            values: Mutex::new(values),
        })
    }

    pub fn snapshot(&self) -> Preferences {
        self.values.lock().unwrap().clone()
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        if !KEYS.contains(&key) || value.len() as u64 > MAX_FILE {
            bail!("Invalid renderer setting");
        }
        let mut values = self.values.lock().unwrap();
        if values.get(key).is_some_and(|existing| existing == value) {
            return Ok(());
        }
        let old = values.insert(key.to_owned(), value.to_owned());
        if let Err(error) = persist(&self.path, &values) {
            if let Some(old) = old {
                values.insert(key.to_owned(), old);
            } else {
                values.remove(key);
            }
            return Err(error);
        }
        Ok(())
    }
}

fn persist(path: &Path, values: &Preferences) -> Result<()> {
    let json = serde_json::to_vec(values)?;
    if json.len() as u64 > MAX_FILE {
        bail!("Renderer settings are too large");
    }
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing settings directory")?)?;
    temporary.write_all(&json)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

fn migrate(previous: &Path) -> Result<Preferences> {
    let directory = tempfile::tempdir()?;
    let mut total = 0;
    for file in fs::read_dir(previous)? {
        let file = file?;
        if !file.file_type()?.is_file() {
            continue;
        }
        let name = file.file_name();
        let name = name.to_string_lossy();
        if name != "CURRENT"
            && !name.starts_with("MANIFEST-")
            && ![".ldb", ".log", ".sst"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        {
            continue;
        }
        total += file.metadata()?.len();
        if total > 64 * 1024 * 1024 {
            bail!("Previous renderer profile is too large");
        }
        fs::copy(file.path(), directory.path().join(name.as_ref()))?;
    }
    let mut db = rusty_leveldb::DB::open(
        directory.path(),
        rusty_leveldb::Options {
            create_if_missing: false,
            ..Default::default()
        },
    )?;
    let mut values = Preferences::new();
    for key in KEYS {
        let key_bytes = format!("_file://\0\x01{key}");
        if let Some(value) = db.get(key_bytes.as_bytes())
            && let Some(value) = decode(&value)
            && value.len() as u64 <= MAX_FILE
        {
            values.insert((*key).to_owned(), value);
        }
    }
    Ok(values)
}

fn decode(value: &[u8]) -> Option<String> {
    match value.split_first()? {
        (1, rest) => Some(rest.iter().map(|byte| char::from(*byte)).collect()),
        (0, rest) if rest.len() % 2 == 0 => {
            let codepoints: Vec<_> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16(&codepoints).ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_saved_requests_and_aliases_to_the_native_store() {
        let directory = tempfile::tempdir().unwrap();
        let mut leveldb = rusty_leveldb::DB::open(directory.path(), Default::default()).unwrap();
        leveldb
            .put(b"_file://\0\x01librium-client-v1", b"\x01{\"requests\":[]}")
            .unwrap();
        let mut aliases = vec![0];
        for value in "[[\"192.168.10.1\",\"Телефон\"]]".encode_utf16() {
            aliases.extend(value.to_le_bytes());
        }
        leveldb
            .put(b"_file://\0\x01librium-device-aliases", &aliases)
            .unwrap();
        leveldb.flush().unwrap();
        drop(leveldb);
        let values = migrate(directory.path()).unwrap();
        assert_eq!(values["librium-client-v1"], "{\"requests\":[]}");
        assert_eq!(
            values["librium-device-aliases"],
            "[[\"192.168.10.1\",\"Телефон\"]]"
        );
        let path = directory.path().join("renderer.json");
        persist(&path, &values).unwrap();
        assert_eq!(Renderer::open(directory.path()).unwrap().snapshot(), values);
    }
}
