use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"ASTRIXFW";
const HEADER_LEN: u64 = 12;
const ENTRY_FIXED_LEN: u64 = 18;
const MAX_KEY_LEN: usize = 251;

// A key is a single filename component; reserve space for the ".bin" suffix.
fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY_LEN).contains(&key.len())
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn open_input(path: &Path) -> io::Result<File> {
    if !fs::metadata(path).map_err(|e| at(path, e))?.is_file() {
        return Err(invalid(format!(
            "{}: expected a regular file",
            path.display()
        )));
    }
    File::open(path).map_err(|e| at(path, e))
}

fn new_output(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = BufWriter::new(File::create_new(path).map_err(|e| at(path, e))?);
    if let Err(e) = write(&mut file).and_then(|_| file.flush()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(at(path, e));
    }
    Ok(())
}

fn copy_bytes(input: &mut impl Read, output: &mut impl Write, length: u64) -> io::Result<()> {
    if io::copy(&mut input.take(length), output)? != length {
        return Err(invalid("truncated firmware image"));
    }
    Ok(())
}

struct Entry {
    key: String,
    offset: u64,
    length: u64,
}

impl Entry {
    fn write(&self, output: &mut impl Write) -> io::Result<()> {
        output.write_all(&(self.key.len() as u16).to_le_bytes())?;
        output.write_all(self.key.as_bytes())?;
        output.write_all(&self.offset.to_le_bytes())?;
        output.write_all(&self.length.to_le_bytes())
    }
}

pub(super) fn create(package: &Path, specs: &[&str]) -> io::Result<()> {
    let count = u32::try_from(specs.len()).map_err(|_| invalid("too many firmware images"))?;
    let mut inputs = Vec::new();
    let mut keys = HashSet::new();
    let mut offset = HEADER_LEN;
    for spec in specs {
        let (key, path) = spec
            .split_once('=')
            .ok_or_else(|| invalid("expected key=file"))?;
        if !valid_key(key) {
            return Err(invalid(format!("invalid firmware key: {key:?}")));
        }
        if !keys.insert(key) {
            return Err(invalid(format!("duplicate firmware key: {key}")));
        }
        let file = open_input(Path::new(path))?;
        let length = file.metadata()?.len();
        inputs.push((
            Entry {
                key: key.to_owned(),
                offset: 0,
                length,
            },
            file,
        ));
        offset += ENTRY_FIXED_LEN + key.len() as u64;
    }
    for (entry, _) in &mut inputs {
        entry.offset = offset;
        offset = offset
            .checked_add(entry.length)
            .ok_or_else(|| invalid("package too large"))?;
    }
    new_output(package, |out| {
        out.write_all(MAGIC)?;
        out.write_all(&count.to_le_bytes())?;
        for (entry, _) in &inputs {
            entry.write(out)?;
        }
        for (entry, mut file) in inputs {
            copy_bytes(&mut file, out, entry.length)?;
            if file.metadata()?.len() != entry.length {
                return Err(invalid(format!("image size changed: {}", entry.key)));
            }
        }
        Ok(())
    })
}

fn bytes<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    input.read_exact(&mut data)?;
    Ok(data)
}

struct Archive {
    file: BufReader<File>,
    entries: Vec<Entry>,
}

impl Archive {
    fn open(path: &Path) -> io::Result<Self> {
        let file = open_input(path)?;
        Self::read_index(file).map_err(|e| at(path, e))
    }

    fn read_index(input: File) -> io::Result<Self> {
        let size = input.metadata()?.len();
        let mut file = BufReader::new(input);
        if &bytes(&mut file)? != MAGIC {
            return Err(invalid("not an Astrix firmware package"));
        }
        let count = u32::from_le_bytes(bytes(&mut file)?);
        if count == 0 || u64::from(count) > size.saturating_sub(HEADER_LEN) / (ENTRY_FIXED_LEN + 1)
        {
            return Err(invalid("invalid firmware entry count"));
        }
        let mut entries = Vec::new();
        let mut keys = HashSet::new();
        for _ in 0..count {
            let n = usize::from(u16::from_le_bytes(bytes(&mut file)?));
            if !(1..=MAX_KEY_LEN).contains(&n) {
                return Err(invalid("invalid firmware key length"));
            }
            let mut key = vec![0; n];
            file.read_exact(&mut key)?;
            let key = String::from_utf8(key).map_err(|_| invalid("invalid firmware key"))?;
            if !valid_key(&key) || !keys.insert(key.clone()) {
                return Err(invalid(format!(
                    "duplicate or invalid firmware key: {key:?}"
                )));
            }
            entries.push(Entry {
                key,
                offset: u64::from_le_bytes(bytes(&mut file)?),
                length: u64::from_le_bytes(bytes(&mut file)?),
            });
        }
        let mut next = file.stream_position()?;
        for entry in &entries {
            if entry.offset != next || entry.length > size.saturating_sub(next) {
                return Err(invalid(format!("invalid image bounds for {}", entry.key)));
            }
            next += entry.length;
        }
        if next != size {
            return Err(invalid("unexpected data after firmware images"));
        }
        Ok(Self { file, entries })
    }
}

pub(super) fn list(path: &Path) -> io::Result<()> {
    let archive = Archive::open(path)?;
    let mut out = io::stdout().lock();
    for entry in archive.entries {
        writeln!(out, "{}", entry.key)?;
    }
    Ok(())
}

pub(super) fn extract(path: &Path, key: Option<&str>, output: Option<&Path>) -> io::Result<()> {
    let mut archive = Archive::open(path)?;
    let mut selected = Vec::new();
    for entry in &archive.entries {
        if key.is_some_and(|key| key != entry.key) {
            continue;
        }
        let path = output
            .map(PathBuf::from)
            .unwrap_or_else(|| format!("{}.bin", entry.key).into());
        match path.symlink_metadata() {
            Ok(_) => return Err(at(&path, io::Error::from(ErrorKind::AlreadyExists))),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(at(&path, e)),
        }
        selected.push((entry, path));
    }
    if selected.is_empty() {
        return Err(invalid(format!(
            "firmware key not found: {}",
            key.unwrap_or_default()
        )));
    }
    for (entry, path) in selected {
        archive.file.seek(SeekFrom::Start(entry.offset))?;
        new_output(&path, |out| {
            copy_bytes(&mut archive.file, out, entry.length)
        })?;
    }
    Ok(())
}

pub(super) type Images = BTreeMap<String, Box<[u8]>>;

pub(super) fn load(path: &Path) -> io::Result<Images> {
    let mut archive = Archive::open(path)?;
    let mut images = Images::new();
    for entry in archive.entries {
        // The index requires contiguous payloads in this order. Keep one
        // immutable copy in the service; the source file may change or vanish.
        let mut data = Vec::new();
        let length =
            usize::try_from(entry.length).map_err(|_| invalid("image too large for this host"))?;
        data.try_reserve_exact(length).map_err(io::Error::other)?;
        copy_bytes(&mut archive.file, &mut data, entry.length)?;
        images.insert(entry.key, data.into_boxed_slice());
    }
    Ok(images)
}
