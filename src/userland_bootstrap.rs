use crate::{jfs, vfs};

const INSTALLER_DIRECTORY: &[u8] = b"/var/lib/shinu/installer";
const STATE_PATH: &[u8] = b"/var/lib/shinu/installer/manifest";
const STATE_STAGE_PATH: &[u8] = b"/var/lib/shinu/installer/manifest.stage";

const DIRECTORIES: [&[u8]; 6] = [
    b"/bin",
    b"/etc",
    b"/var",
    b"/var/lib",
    b"/var/lib/shinu",
    INSTALLER_DIRECTORY,
];

const RELEASE_FILE: &[u8] = concat!(
    "NAME=\"Shinu OS\"\n",
    "VERSION_ID=\"",
    env!("CARGO_PKG_VERSION"),
    "\"\n",
    "USERLAND_BUNDLE_FORMAT=\"1\"\n",
)
.as_bytes();

const BUNDLE_MANIFEST: &[u8] = b"SHINU-USERLAND-BUNDLE\nformat=1\n/etc/os-release\n/bin/sh.elf\n/bin/test.elf\n/bin/capacity.elf\n/bin/fault.elf\n/bin/edit.elf\n";

struct BundleFile {
    path: &'static [u8],
    stage_path: &'static [u8],
    contents: &'static [u8],
    expected_len: usize,
}

const SH: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/sh"));
const TEST: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/test"));
const CAPACITY: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/capacity"));
const FAULT: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/fault"));
const EDIT: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/edit"));

#[cfg(feature = "smp-test-hooks")]
pub fn shell_binary_for_test() -> &'static [u8] {
    SH
}

const SYSTEM_FILES: [BundleFile; 6] = [
    BundleFile {
        path: b"/etc/os-release",
        stage_path: b"/var/lib/shinu/installer/os-release.stage",
        contents: RELEASE_FILE,
        expected_len: RELEASE_FILE.len(),
    },
    BundleFile {
        path: b"/bin/sh.elf",
        stage_path: b"/var/lib/shinu/installer/sh.elf.stage",
        contents: SH,
        expected_len: SH.len(),
    },
    BundleFile {
        path: b"/bin/test.elf",
        stage_path: b"/var/lib/shinu/installer/test.elf.stage",
        contents: TEST,
        expected_len: TEST.len(),
    },
    BundleFile {
        path: b"/bin/capacity.elf",
        stage_path: b"/var/lib/shinu/installer/capacity.elf.stage",
        contents: CAPACITY,
        expected_len: CAPACITY.len(),
    },
    BundleFile {
        path: b"/bin/fault.elf",
        stage_path: b"/var/lib/shinu/installer/fault.elf.stage",
        contents: FAULT,
        expected_len: FAULT.len(),
    },
    BundleFile {
        path: b"/bin/edit.elf",
        stage_path: b"/var/lib/shinu/installer/edit.elf.stage",
        contents: EDIT,
        expected_len: EDIT.len(),
    },
];

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum InstallOutcome {
    Installed,
    AlreadyInstalled,
}

#[derive(Clone, Copy)]
pub enum InstallError {
    Conflict(&'static [u8]),
    Filesystem(vfs::VfsError),
    Verification(&'static [u8]),
    WriteFailed(&'static [u8]),
}

fn is_not_found(error: vfs::VfsError) -> bool {
    matches!(error, vfs::VfsError::Jfs(jfs::Error::NotFound))
}

fn is_path_type_conflict(error: vfs::VfsError) -> bool {
    matches!(
        error,
        vfs::VfsError::Jfs(jfs::Error::NotDirectory | jfs::Error::IsDirectory)
    )
}

fn directory_exists(path: &'static [u8]) -> Result<bool, InstallError> {
    match vfs::open_directory(path) {
        Ok(directory) => {
            drop(directory);
            Ok(true)
        }
        Err(error) if is_not_found(error) => Ok(false),
        Err(error) if is_path_type_conflict(error) => Err(InstallError::Conflict(path)),
        Err(error) => Err(InstallError::Filesystem(error)),
    }
}

fn existing_file_matches(
    path: &'static [u8],
    expected: &[u8],
) -> Result<Option<bool>, InstallError> {
    match vfs::open(path) {
        Ok(mut file) => file_matches(&mut file, expected).map(Some),
        Err(error) if is_not_found(error) => Ok(None),
        Err(error) if is_path_type_conflict(error) => Err(InstallError::Conflict(path)),
        Err(vfs::VfsError::Jfs(jfs::Error::AlreadyExists)) => Err(InstallError::Conflict(path)),
        Err(error) => Err(InstallError::Filesystem(error)),
    }
}

fn staging_path_is_file_or_missing(path: &'static [u8]) -> Result<(), InstallError> {
    match vfs::open(path) {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(error) if is_not_found(error) => Ok(()),
        Err(error) if is_path_type_conflict(error) => Err(InstallError::Conflict(path)),
        Err(error) => Err(InstallError::Filesystem(error)),
    }
}

fn file_matches(file: &mut vfs::File, expected: &[u8]) -> Result<bool, InstallError> {
    file.refresh().map_err(InstallError::Filesystem)?;
    if file.size() != expected.len() as u64 {
        return Ok(false);
    }

    file.rewind();
    let mut buffer = [0u8; jfs::BLOCK_SIZE];
    let mut offset = 0usize;
    while offset < expected.len() {
        let requested = (expected.len() - offset).min(buffer.len());
        let count = vfs::read(file, &mut buffer[..requested]).map_err(InstallError::Filesystem)?;
        if count == 0 || count > requested {
            return Ok(false);
        }
        if buffer[..count] != expected[offset..offset + count] {
            return Ok(false);
        }
        offset += count;
    }

    let mut extra = [0u8; 1];
    Ok(vfs::read(file, &mut extra).map_err(InstallError::Filesystem)? == 0)
}

fn write_payload(
    file: &mut vfs::File,
    path: &'static [u8],
    contents: &[u8],
) -> Result<(), InstallError> {
    file.set_len(0).map_err(InstallError::Filesystem)?;
    let written = vfs::write(file, contents).map_err(InstallError::Filesystem)?;
    if written != contents.len() {
        return Err(InstallError::WriteFailed(path));
    }
    file.refresh().map_err(InstallError::Filesystem)?;
    if !file_matches(file, contents)? {
        return Err(InstallError::Verification(path));
    }
    Ok(())
}

fn install_file(entry: &BundleFile) -> Result<bool, InstallError> {
    if entry.contents.len() != entry.expected_len {
        return Err(InstallError::Verification(entry.path));
    }

    match existing_file_matches(entry.path, entry.contents)? {
        Some(true) => return Ok(false),
        Some(false) => return Err(InstallError::Conflict(entry.path)),
        None => {}
    }

    let mut staging = match vfs::open(entry.stage_path) {
        Ok(file) => file,
        Err(error) if is_not_found(error) => {
            vfs::create(entry.stage_path).map_err(InstallError::Filesystem)?
        }
        Err(error) if is_path_type_conflict(error) => {
            return Err(InstallError::Conflict(entry.stage_path));
        }
        Err(error) => return Err(InstallError::Filesystem(error)),
    };

    if !file_matches(&mut staging, entry.contents)? {
        write_payload(&mut staging, entry.stage_path, entry.contents)?;
    }
    drop(staging);

    vfs::rename(entry.stage_path, entry.path).map_err(InstallError::Filesystem)?;

    let mut installed = vfs::open(entry.path).map_err(InstallError::Filesystem)?;
    if !file_matches(&mut installed, entry.contents)? {
        return Err(InstallError::Verification(entry.path));
    }
    Ok(true)
}

fn ensure_directory(path: &'static [u8]) -> Result<bool, InstallError> {
    if directory_exists(path)? {
        return Ok(false);
    }
    match vfs::create_directory(path) {
        Ok(()) => Ok(true),
        Err(vfs::VfsError::Jfs(jfs::Error::AlreadyExists)) if directory_exists(path)? => Ok(false),
        Err(error) if is_path_type_conflict(error) => Err(InstallError::Conflict(path)),
        Err(error) => Err(InstallError::Filesystem(error)),
    }
}

pub fn install() -> Result<InstallOutcome, InstallError> {
    // Validate the persistent state and every existing destination before making
    // any changes. A conflict therefore cannot cause earlier bundle files to be
    // installed as a side effect.
    match existing_file_matches(STATE_PATH, BUNDLE_MANIFEST)? {
        Some(true) | None => {}
        Some(false) => return Err(InstallError::Conflict(STATE_PATH)),
    }

    let mut missing_directories = [false; DIRECTORIES.len()];
    for (index, path) in DIRECTORIES.iter().enumerate() {
        missing_directories[index] = !directory_exists(path)?;
    }

    let mut missing_files = [false; SYSTEM_FILES.len()];
    for (index, entry) in SYSTEM_FILES.iter().enumerate() {
        match existing_file_matches(entry.path, entry.contents)? {
            Some(true) => {}
            Some(false) => return Err(InstallError::Conflict(entry.path)),
            None => {
                missing_files[index] = true;
                staging_path_is_file_or_missing(entry.stage_path)?;
            }
        }
    }

    let state_missing = existing_file_matches(STATE_PATH, BUNDLE_MANIFEST)?.is_none();
    if state_missing {
        staging_path_is_file_or_missing(STATE_STAGE_PATH)?;
    }

    let mut changed = false;
    for (index, path) in DIRECTORIES.iter().enumerate() {
        if missing_directories[index] {
            changed |= ensure_directory(path)?;
        }
    }

    for (index, entry) in SYSTEM_FILES.iter().enumerate() {
        if missing_files[index] {
            changed |= install_file(entry)?;
        }
    }

    // The state manifest is deliberately published last.
    if state_missing {
        let state = BundleFile {
            path: STATE_PATH,
            stage_path: STATE_STAGE_PATH,
            contents: BUNDLE_MANIFEST,
            expected_len: BUNDLE_MANIFEST.len(),
        };
        changed |= install_file(&state)?;
    }

    Ok(if changed {
        InstallOutcome::Installed
    } else {
        InstallOutcome::AlreadyInstalled
    })
}
