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

enum Source {
    File(File),
    Previous(u64),
}
struct Input {
    entry: Entry,
    source: Source,
}

fn inputs(specs: &[&str]) -> io::Result<Vec<Input>> {
    let mut result = Vec::new();
    let mut keys = HashSet::new();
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
        result.push(Input {
            entry: Entry {
                key: key.into(),
                offset: 0,
                length,
            },
            source: Source::File(file),
        });
    }
    Ok(result)
}
fn write_archive(
    out: &mut BufWriter<File>,
    mut members: Vec<Input>,
    mut old: Option<&mut BufReader<File>>,
) -> io::Result<()> {
    let count = u32::try_from(members.len()).map_err(|_| invalid("too many firmware images"))?;
    let mut offset = members.iter().try_fold(HEADER_LEN, |n, m| {
        n.checked_add(ENTRY_FIXED_LEN + m.entry.key.len() as u64)
            .ok_or_else(|| invalid("package too large"))
    })?;
    out.write_all(MAGIC)?;
    out.write_all(&count.to_le_bytes())?;
    for m in &mut members {
        m.entry.offset = offset;
        offset = offset
            .checked_add(m.entry.length)
            .ok_or_else(|| invalid("package too large"))?;
        m.entry.write(out)?;
    }
    for m in members {
        match m.source {
            Source::File(mut file) => {
                copy_bytes(&mut file, out, m.entry.length)?;
                if file.metadata()?.len() != m.entry.length {
                    return Err(invalid(format!("image size changed: {}", m.entry.key)));
                }
            }
            Source::Previous(offset) => {
                let f = old.as_deref_mut().expect("existing archive");
                f.seek(SeekFrom::Start(offset))?;
                copy_bytes(f, out, m.entry.length)?;
            }
        }
    }
    Ok(())
}
pub(super) fn create(path: &Path, specs: &[&str]) -> io::Result<()> {
    let sources = inputs(specs)?;
    new_output(path, |out| write_archive(out, sources, None))
}
pub(super) fn update(path: &Path, specs: &[&str]) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    // A waiter may open the previous inode just before a concurrent rename.
    // Lock and recheck its identity; never lock the user's entire directory.
    let mut archive = loop {
        let candidate = open_input(path)?;
        candidate.lock()?;
        let named = path.symlink_metadata()?;
        if !named.is_file() {
            return Err(invalid("expected a regular firmware package"));
        }
        let locked = candidate.metadata()?;
        if (locked.dev(), locked.ino()) == (named.dev(), named.ino()) {
            break Archive::read_index(candidate).map_err(|e| at(path, e))?;
        }
    };
    let replacements = inputs(specs)?;
    let mut additions: Vec<Option<Input>> = replacements.into_iter().map(Some).collect();
    let mut members = Vec::new();
    for entry in archive.entries {
        if let Some(slot) = additions
            .iter_mut()
            .find(|m| m.as_ref().is_some_and(|m| m.entry.key == entry.key))
        {
            members.push(slot.take().unwrap());
        } else {
            let offset = entry.offset;
            members.push(Input {
                entry,
                source: Source::Previous(offset),
            });
        }
    }
    members.extend(additions.into_iter().flatten());
    // Create the temporary file exclusively, in the same directory as the target.
    let (tmp, file) = (0u64..)
        .find_map(|i| {
            let p = parent.join(format!(".astrix-fw-{}-{i}.tmp", std::process::id()));
            match File::create_new(&p) {
                Ok(f) => Some(Ok((p, f))),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .unwrap()?;
    let result = (|| {
        file.set_permissions(archive.file.get_ref().metadata()?.permissions())?;
        let mut out = BufWriter::new(file);
        write_archive(&mut out, members, Some(&mut archive.file))?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        fs::rename(&tmp, path)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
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
