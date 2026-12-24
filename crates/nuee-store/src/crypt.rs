//! tar packing with strict unpacking rules, and pqbox encryption (suite `pqbox-max`).
//!
//! The archive is encrypted as a whole so that file names never leave the machine in clear.
//! The link (`FileLink.key`) carries a 32-byte seed; HKDF-SHA-256 expands it into a
//! `pqbox-max` KEM key (ML-KEM-1024 + ECDH P-384). The encrypted file is
//!
//! ```text
//! version (1 byte, FILE_VERSION)
//! sealed box (pqbox-max, to the seed's KEM key) of a fresh 32-byte file key
//! chunk 0 || chunk 1 || ... || chunk n
//! chunk i = pqbox AEAD (XChaCha20-Poly1305, file key) of 64 KiB of plaintext,
//!           with associated data "nuee/v1/file" || i (u64 BE) || last (1 byte)
//! ```
//!
//! An unknown version byte is refused. Every chunk but the last holds exactly 64 KiB; the last one, flagged in its associated
//! data, holds 0 to 64 KiB. Reordered, dropped, truncated or appended chunks fail to decrypt.
//! The file key is fresh for every file, so chunks cannot move between files either. Like
//! age's STREAM construction, this only frames pqbox primitives: nothing is implemented here.

use std::io::{self, Read, Write};

use nuee_proto::{SUITE, derive_key, rng};
use pqbox::aead::{self, Algorithm};
use pqbox::kem;

use crate::StoreError;

/// Version byte at the start of every encrypted file; any other value is refused.
pub const FILE_VERSION: u8 = 1;
/// Plaintext bytes per chunk.
pub const CHUNK: usize = 64 * 1024;
/// HKDF label turning a link seed into its KEM key.
const KEY_FILE: &[u8] = b"nuee/v1/file-key";
/// Associated data prefix of every chunk.
const CHUNK_AAD: &[u8] = b"nuee/v1/file";
/// Bytes a chunk adds to its plaintext: pqbox header, nonce and tag.
const CHUNK_OVERHEAD: usize = pqbox::format::HEADER_LEN + aead::XCHACHA_NONCE_LEN + aead::TAG_LEN;
/// Encoded size of a full chunk.
const FRAME: usize = CHUNK + CHUNK_OVERHEAD;

// ---------------------------------------------------------------------------------------------
// Keys.

/// The 32-byte seed carried by file links, from which the `pqbox-max` KEM key of the content
/// is derived.
#[derive(Clone, PartialEq, Eq)]
pub struct FileKey(pub [u8; 32]);

impl std::fmt::Debug for FileKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileKey(..)")
    }
}

impl FileKey {
    /// A fresh key from the system random source.
    pub fn generate() -> Result<FileKey, StoreError> {
        let a = nuee_proto::new_secret16()?;
        let b = nuee_proto::new_secret16()?;
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(&a);
        key[16..].copy_from_slice(&b);
        Ok(FileKey(key))
    }

    /// The `pqbox-max` KEM key this seed stands for (HKDF-SHA-256 of the seed).
    pub fn kem_key(&self) -> kem::SecretKey {
        derive_key(&self.0, KEY_FILE, kem::secret_key_len(SUITE), |raw| {
            kem::SecretKey::from_raw(SUITE, raw)
        })
    }
}

/// Size of the header of every encrypted file: version byte and sealed file key.
pub fn header_len() -> usize {
    1 + aead::KEY_LEN + pqbox::seal::overhead(SUITE)
}

/// Size of the encryption of `plain` bytes.
pub fn ciphertext_len(plain: u64) -> u64 {
    let chunk = CHUNK as u64;
    let chunks = plain.div_ceil(chunk).max(1);
    header_len() as u64 + plain + chunks * CHUNK_OVERHEAD as u64
}

// ---------------------------------------------------------------------------------------------
// Encryption.

fn chunk_aad(index: u64, last: bool) -> Vec<u8> {
    [CHUNK_AAD, &index.to_be_bytes(), &[u8::from(last)]].concat()
}

/// Reads until `buf` is full or the input ends; returns the bytes read.
fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let Some(rest) = buf.get_mut(n..) else { break };
        match r.read(rest) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn pqbox_failure(what: &str, e: pqbox::Error) -> StoreError {
    StoreError::Store(format!("cannot {what}: {e}"))
}

/// Encrypts everything read from `plaintext` into `out` with a fresh key, which is returned.
pub fn encrypt<R: Read, W: Write>(mut plaintext: R, mut out: W) -> Result<FileKey, StoreError> {
    let key = FileKey::generate()?;
    let mut rng = rng();
    let file_key = aead::generate_key(&mut rng);
    let header = pqbox::seal(key.kem_key().public_key(), &file_key[..], &mut rng)
        .map_err(|e| pqbox_failure("seal the file key", e))?;
    out.write_all(&[FILE_VERSION])?;
    out.write_all(&header)?;
    let mut cur = vec![0u8; CHUNK];
    let mut next = vec![0u8; CHUNK];
    let mut n = read_full(&mut plaintext, &mut cur)?;
    let mut index = 0u64;
    loop {
        let (last, m) = if n < CHUNK {
            (true, 0)
        } else {
            let m = read_full(&mut plaintext, &mut next)?;
            (m == 0, m)
        };
        let part = cur.get(..n).unwrap_or_default();
        let frame = aead::encrypt(
            Algorithm::XChaCha20Poly1305,
            &file_key[..],
            part,
            &chunk_aad(index, last),
            &mut rng,
        )
        .map_err(|e| pqbox_failure("encrypt", e))?;
        out.write_all(&frame)?;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        n = m;
        index += 1;
    }
    out.flush()?;
    Ok(key)
}

/// Decrypts `ciphertext` with `key` into `out`. Returns the plaintext size.
///
/// A wrong key and any altered byte are both reported as [`StoreError::Decrypt`]; nothing
/// written to `out` can be trusted after an error.
pub fn decrypt<R: Read, W: Write>(
    mut ciphertext: R,
    key: &FileKey,
    mut out: W,
) -> Result<u64, StoreError> {
    let mut header = vec![0u8; header_len()];
    if read_full(&mut ciphertext, &mut header)? < header.len() {
        return Err(StoreError::Decrypt(
            "not an encrypted nuee file, or truncated".into(),
        ));
    }
    let (version, sealed) = header
        .split_first()
        .ok_or_else(|| StoreError::Decrypt("not an encrypted nuee file, or truncated".into()))?;
    if *version != FILE_VERSION {
        return Err(StoreError::Decrypt(format!(
            "encrypted file format version {version} is not supported; update nuee"
        )));
    }
    let file_key = pqbox::open(&key.kem_key(), sealed).map_err(|_| {
        StoreError::Decrypt(
            "the link's key does not open this file (wrong key or altered header)".into(),
        )
    })?;
    let corrupted = || StoreError::Decrypt("the ciphertext is corrupted or truncated".into());
    let mut cur = vec![0u8; FRAME];
    let mut next = vec![0u8; FRAME];
    let mut n = read_full(&mut ciphertext, &mut cur)?;
    let mut total = 0u64;
    let mut index = 0u64;
    loop {
        let (last, m) = if n < FRAME {
            (true, 0)
        } else {
            let m = read_full(&mut ciphertext, &mut next)?;
            (m == 0, m)
        };
        let frame = cur.get(..n).unwrap_or_default();
        let plain =
            aead::decrypt(&file_key, frame, &chunk_aad(index, last)).map_err(|_| corrupted())?;
        out.write_all(&plain)?;
        total += plain.len() as u64;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        n = m;
        index += 1;
    }
    out.flush()?;
    Ok(total)
}

/// Encrypts `plaintext` in memory with a fresh key.
pub fn encrypt_bytes(plaintext: &[u8]) -> Result<(Vec<u8>, FileKey), StoreError> {
    let len = usize::try_from(ciphertext_len(plaintext.len() as u64)).unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(len);
    let key = encrypt(plaintext, &mut out)?;
    Ok((out, key))
}

/// Decrypts `ciphertext` in memory.
pub fn decrypt_bytes(ciphertext: &[u8], key: &FileKey) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::with_capacity(ciphertext.len());
    decrypt(ciphertext, key, &mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Archive path rules.

/// Splits an archive path into safe components: relative, no `..`, no empty name, no
/// backslash, NUL or other control character (names are printed on terminals). `.` components
/// are dropped.
pub fn safe_components(raw: &[u8]) -> Result<Vec<String>, StoreError> {
    let shown = || String::from_utf8_lossy(raw).escape_debug().to_string();
    let s = std::str::from_utf8(raw).map_err(|_| StoreError::UnsafePath(shown()))?;
    if s.starts_with('/') || s.contains('\\') || s.chars().any(char::is_control) {
        return Err(StoreError::UnsafePath(shown()));
    }
    let mut out = Vec::new();
    for part in s.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(StoreError::UnsafePath(shown())),
            p => out.push(p.to_owned()),
        }
    }
    if out.is_empty() {
        return Err(StoreError::UnsafePath(shown()));
    }
    Ok(out)
}

enum Kind {
    File,
    Dir,
}

fn entry_kind<R: Read>(entry: &tar::Entry<'_, R>, name: &str) -> Result<Kind, StoreError> {
    let t = entry.header().entry_type();
    if t.is_file() {
        Ok(Kind::File)
    } else if t.is_dir() {
        Ok(Kind::Dir)
    } else {
        Err(StoreError::UnsafePath(format!(
            "{name}: only regular files and directories are allowed"
        )))
    }
}

fn header(kind: tar::EntryType, size: u64, mode: u32) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_size(size);
    h.set_mode(mode);
    h.set_mtime(0);
    h
}

/// Builds a tar archive in memory from `(relative name, bytes)` pairs.
pub fn pack_bytes(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, StoreError> {
    let mut seen = std::collections::HashSet::new();
    let mut builder = tar::Builder::new(Vec::new());
    for (name, bytes) in files {
        let name = safe_components(name.as_bytes())?.join("/");
        if !seen.insert(name.clone()) {
            return Err(StoreError::Exists(name.into()));
        }
        let mut h = header(tar::EntryType::Regular, bytes.len() as u64, 0o644);
        builder.append_data(&mut h, &name, bytes.as_slice())?;
    }
    Ok(builder.into_inner()?)
}

/// Reads every regular file of a tar archive held in memory, with the same path rules as
/// [`unpack`]. Directories carry no data and are skipped.
pub fn unpack_bytes(tar_bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
    let mut archive = tar::Archive::new(tar_bytes);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = entry.path_bytes().into_owned();
        let name = safe_components(&raw)?.join("/");
        match entry_kind(&entry, &name)? {
            Kind::Dir => {}
            Kind::File => {
                if !seen.insert(name.clone()) {
                    return Err(StoreError::Exists(name.into()));
                }
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                out.push((name, data));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Native file system side.

#[cfg(not(target_family = "wasm"))]
pub use native::{Packed, pack, unpack};

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom};
    use std::path::{Path, PathBuf};

    use super::{Kind, entry_kind, header, safe_components};
    use crate::StoreError;

    /// A tar archive written to an anonymous temporary file.
    #[derive(Debug)]
    pub struct Packed {
        /// The archive, rewound to its start.
        pub file: File,
        /// Archive size in bytes.
        pub size: u64,
        /// Regular files packed.
        pub files: u64,
        /// Symbolic links and special files that were left out.
        pub skipped: Vec<PathBuf>,
    }

    fn utf8_name(path: &Path) -> Result<String, StoreError> {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| StoreError::UnsafePath(format!("{} is not UTF-8", path.display())))
    }

    /// Packs files and directories into a temporary tar file. Each argument is stored under
    /// its own name; directories keep their relative layout. Symbolic links are never
    /// followed: they are skipped and listed in [`Packed::skipped`].
    pub fn pack(paths: &[PathBuf]) -> Result<Packed, StoreError> {
        let file = tempfile::tempfile()?;
        let mut builder = tar::Builder::new(file);
        let mut skipped = Vec::new();
        let mut files = 0u64;
        let mut names = std::collections::HashSet::new();
        for path in paths {
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() {
                skipped.push(path.clone());
                continue;
            }
            let base = match path.file_name() {
                Some(n) => PathBuf::from(n),
                None => fs::canonicalize(path)?
                    .file_name()
                    .map(PathBuf::from)
                    .ok_or_else(|| StoreError::UnsafePath(path.display().to_string()))?,
            };
            let name = utf8_name(&base)?;
            if !names.insert(name.clone()) {
                return Err(StoreError::Exists(base));
            }
            add(&mut builder, path, &name, &meta, &mut files, &mut skipped)?;
        }
        let mut file = builder.into_inner()?;
        let size = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(0))?;
        Ok(Packed {
            file,
            size,
            files,
            skipped,
        })
    }

    fn add(
        builder: &mut tar::Builder<File>,
        path: &Path,
        name: &str,
        meta: &fs::Metadata,
        files: &mut u64,
        skipped: &mut Vec<PathBuf>,
    ) -> Result<(), StoreError> {
        let ft = meta.file_type();
        if ft.is_symlink() {
            skipped.push(path.to_path_buf());
        } else if ft.is_file() {
            safe_components(name.as_bytes())?;
            let f = File::open(path)?;
            let len = f.metadata()?.len();
            add_file(builder, f, name, len)?;
            *files += 1;
        } else if ft.is_dir() {
            safe_components(name.as_bytes())?;
            let mut h = header(tar::EntryType::Directory, 0, 0o755);
            builder.append_data(&mut h, format!("{name}/"), io::empty())?;
            let mut children = fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(|e| e.file_name());
            for child in children {
                let child_name = utf8_name(Path::new(&child.file_name()))?;
                let child_meta = fs::symlink_metadata(child.path())?;
                add(
                    builder,
                    &child.path(),
                    &format!("{name}/{child_name}"),
                    &child_meta,
                    files,
                    skipped,
                )?;
            }
        } else {
            skipped.push(path.to_path_buf());
        }
        Ok(())
    }

    /// Packs the first `len` bytes of `from`. A log or a database may be cut while it is read:
    /// with fewer bytes than its header says, the rest of the archive could not be read back.
    fn add_file<W: io::Write>(
        builder: &mut tar::Builder<W>,
        from: impl Read,
        name: &str,
        len: u64,
    ) -> Result<(), StoreError> {
        let mut h = header(tar::EntryType::Regular, len, 0o644);
        let mut from = from.take(len);
        builder.append_data(&mut h, name, &mut from)?;
        if from.limit() > 0 {
            return Err(StoreError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{name} got shorter while it was read; try again"),
            )));
        }
        Ok(())
    }

    /// Ensures `path` is a real directory (not a link), creating it when missing.
    fn ensure_dir(path: &Path) -> Result<(), StoreError> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => Err(StoreError::UnsafePath(format!(
                "{} is a symbolic link",
                path.display()
            ))),
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(StoreError::Exists(path.to_path_buf())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path)?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Extracts a tar stream under `dest` (created if needed). Only regular files and
    /// directories are accepted; absolute paths, `..`, links and devices are refused, and
    /// no path may go through an existing symbolic link. Existing files are kept unless
    /// `overwrite`. Returns the files written.
    pub fn unpack<R: Read>(
        tar_stream: R,
        dest: &Path,
        overwrite: bool,
    ) -> Result<Vec<PathBuf>, StoreError> {
        fs::create_dir_all(dest)?;
        let mut archive = tar::Archive::new(tar_stream);
        let mut written = Vec::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let raw = entry.path_bytes().into_owned();
            let parts = safe_components(&raw)?;
            let shown = parts.join("/");
            let kind = entry_kind(&entry, &shown)?;
            let (last, parents) = parts
                .split_last()
                .ok_or_else(|| StoreError::UnsafePath(shown.clone()))?;
            let mut target = dest.to_path_buf();
            for p in parents {
                target.push(p);
                ensure_dir(&target)?;
            }
            target.push(last);
            match kind {
                Kind::Dir => ensure_dir(&target)?,
                Kind::File => {
                    let mut opts = OpenOptions::new();
                    opts.write(true);
                    match fs::symlink_metadata(&target) {
                        Ok(m) if m.file_type().is_symlink() => {
                            return Err(StoreError::UnsafePath(format!(
                                "{} is a symbolic link",
                                target.display()
                            )));
                        }
                        Ok(m) if m.is_file() && overwrite => {
                            opts.truncate(true);
                        }
                        Ok(_) => return Err(StoreError::Exists(target)),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            opts.create_new(true);
                        }
                        Err(e) => return Err(e.into()),
                    }
                    let mut out = opts.open(&target)?;
                    io::copy(&mut entry, &mut out)?;
                    written.push(target);
                }
            }
        }
        Ok(written)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A file cut while it is read would shift every file after it in the archive.
        #[test]
        fn a_file_that_shrinks_while_it_is_packed_is_an_error() {
            let mut builder = tar::Builder::new(Vec::new());
            add_file(&mut builder, &b"whole"[..], "a", 5).expect("whole");
            add_file(&mut builder, &b"longer now"[..], "b", 6).expect("cut at its first size");
            let err = add_file(&mut builder, &b"cut"[..], "log", 2000).expect_err("cut");
            assert!(err.to_string().contains("log"), "{err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8)
            .collect()
    }

    fn refused(cipher: &[u8], key: &FileKey) -> bool {
        matches!(decrypt_bytes(cipher, key), Err(StoreError::Decrypt(_)))
    }

    #[test]
    fn round_trips_at_chunk_boundaries() {
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK, 2 * CHUNK + 17] {
            let plain = noise(len);
            let (cipher, key) = encrypt_bytes(&plain).expect("encrypt");
            assert_eq!(cipher.len() as u64, ciphertext_len(len as u64), "{len}");
            assert_eq!(
                decrypt_bytes(&cipher, &key).expect("decrypt"),
                plain,
                "{len}"
            );
        }
    }

    #[test]
    fn every_file_gets_a_fresh_key() {
        let (a, ka) = encrypt_bytes(b"same").expect("encrypt");
        let (b, kb) = encrypt_bytes(b"same").expect("encrypt");
        assert_ne!(ka, kb);
        assert_ne!(a, b);
    }

    #[test]
    fn a_wrong_key_is_refused() {
        let (cipher, key) = encrypt_bytes(&noise(1000)).expect("encrypt");
        let mut other = key.clone();
        other.0[0] ^= 1;
        let err = decrypt_bytes(&cipher, &other).expect_err("wrong key");
        assert!(err.to_string().contains("wrong key"), "{err}");
        assert!(refused(&cipher, &FileKey::generate().expect("key")));
    }

    #[test]
    fn tampering_is_refused() {
        let plain = noise(2 * CHUNK + 100);
        let (cipher, key) = encrypt_bytes(&plain).expect("encrypt");
        let header = header_len();
        // A flipped bit in the version byte, the sealed header, each chunk and the last tag.
        for at in [0, 10, header + 40, header + FRAME + 40, cipher.len() - 1] {
            let mut bad = cipher.clone();
            bad[at] ^= 1;
            assert!(refused(&bad, &key), "byte {at}");
        }
        // Truncated: inside the header, a whole final chunk dropped, the last byte dropped.
        for len in [header - 1, header + 2 * FRAME, cipher.len() - 1] {
            assert!(refused(&cipher[..len], &key), "truncated to {len}");
        }
        // Appended bytes, and an extra copy of a full chunk.
        let mut longer = cipher.clone();
        longer.push(0);
        assert!(refused(&longer, &key));
        let mut repeated = cipher[..header + FRAME].to_vec();
        repeated.extend_from_slice(&cipher[header..]);
        assert!(refused(&repeated, &key));
        // The two full chunks swapped.
        let mut swapped = cipher[..header].to_vec();
        swapped.extend_from_slice(&cipher[header + FRAME..header + 2 * FRAME]);
        swapped.extend_from_slice(&cipher[header..header + FRAME]);
        swapped.extend_from_slice(&cipher[header + 2 * FRAME..]);
        assert!(refused(&swapped, &key));
    }

    #[test]
    fn an_unknown_version_is_refused() {
        let (mut cipher, key) = encrypt_bytes(b"versioned").expect("encrypt");
        assert_eq!(cipher[0], FILE_VERSION);
        for version in [0, 2, 255] {
            cipher[0] = version;
            let err = decrypt_bytes(&cipher, &key).expect_err("unknown version");
            assert!(err.to_string().contains("not supported"), "{err}");
        }
    }

    #[test]
    fn chunks_do_not_move_between_files() {
        let (a, key) = encrypt_bytes(&noise(10)).expect("encrypt");
        let (b, _) = encrypt_bytes(&noise(10)).expect("encrypt");
        let mut mixed = a[..header_len()].to_vec();
        mixed.extend_from_slice(&b[header_len()..]);
        assert!(refused(&mixed, &key));
    }

    #[test]
    fn components_refuse_control_characters() {
        for raw in [
            &b"a\x1b[2Jb.txt"[..],
            b"dir/\x07bell",
            b"line\nbreak",
            b"tab\there",
            b"del\x7f",
            "c1\u{9b}31m".as_bytes(),
        ] {
            let e = safe_components(raw).expect_err("control character accepted");
            let StoreError::UnsafePath(shown) = e else {
                panic!("wrong error {e:?}");
            };
            assert!(!shown.chars().any(char::is_control), "{shown:?}");
        }
        assert!(safe_components("caf\u{e9}/\u{1f600}.txt".as_bytes()).is_ok());
    }

    #[test]
    fn components_rules() {
        assert!(safe_components(b"a/b/c.txt").is_ok());
        assert_eq!(
            safe_components(b"./a//b").expect("ok"),
            vec!["a".to_owned(), "b".to_owned()]
        );
        for bad in [
            &b"../evil"[..],
            b"/etc/passwd",
            b"a/../../b",
            b"",
            b".",
            b"a\\b",
        ] {
            assert!(safe_components(bad).is_err(), "{:?}", bad);
        }
    }

    /// What extraction refuses is refused here: the archive would otherwise take the place of a
    /// good one and never open.
    #[cfg(all(unix, not(target_family = "wasm")))]
    #[test]
    fn a_name_that_cannot_be_extracted_is_not_packed() {
        let dir = tempfile::tempdir().expect("dir");
        for name in ["two\nlines", "back\\slash"] {
            let folder = dir.path().join("folder");
            std::fs::create_dir_all(&folder).expect("dir");
            let bad = folder.join(name);
            std::fs::write(&bad, b"x").expect("file");
            for path in [bad.clone(), folder] {
                let err = pack(&[path]).expect_err("refused");
                assert!(matches!(err, StoreError::UnsafePath(_)), "{err}");
            }
            std::fs::remove_file(bad).expect("remove");
        }
    }
}
