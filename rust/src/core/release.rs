use super::argparse::Args;
use super::cli::{mod_src, walk_files};
use super::config::repo_root;
use super::utils::{atomic_write_text, Error, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const PROJECT: &str = "factorio-ai-commander-space-age";
// Program and source packages carry the crate version; the mod zip keeps its own version.
const VERSION: &str = env!("CARGO_PKG_VERSION");
const BINARIES: [&str; 6] = [
    "fai",
    "fai-setup",
    "fai-rcon",
    "fai-mcp",
    "fai-agent",
    "fai-launcher",
];
const SOURCE_DIRS: [&str; 7] = [".github", "docs", "mod", "native", "rust", "scripts", "server"];
const SOURCE_FILES: [&str; 9] = [
    ".gitattributes",
    ".gitignore",
    "CHANGELOG.md",
    "CODE_OF_CONDUCT.md",
    "CONTRIBUTING.md",
    "LICENSE",
    "README.md",
    "README.zh-CN.md",
    "SECURITY.md",
];
type Entries = BTreeMap<String, PathBuf>;

fn archive_path(path: &Path) -> Result<String> {
    let parts = path
        .components()
        .map(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .filter(|name| !name.contains(['\\', '\0']))
                .ok_or_else(|| Error::Value(format!("不支持的归档路径 {}", path.display()))),
            _ => Err(Error::Value(format!("不支持的归档路径 {}", path.display()))),
        })
        .collect::<Result<Vec<_>>>()?;
    if parts.is_empty() {
        return Err(Error::Value("归档条目缺少文件名".into()));
    }
    Ok(parts.join("/"))
}

fn should_pack_mod(path: &Path) -> bool {
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    !matches!(file, ".DS_Store" | "Thumbs.db")
        && !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext, "pyc" | "tmp" | "bak"))
        && !path
            .iter()
            .any(|part| part == ".git" || part == "__pycache__")
}

fn digest(mut stream: impl Read) -> Result<String> {
    let mut sha = Sha256::new();
    let mut buf = [0u8; 32768];
    loop {
        let count = stream.read(&mut buf)?;
        if count == 0 {
            break;
        }
        sha.update(&buf[..count]);
    }
    Ok(format!("{:x}", sha.finalize()))
}

fn zip_err(err: zip::result::ZipError) -> Error {
    Error::Io(err.to_string())
}

fn verify(path: &Path, files: &Entries) -> Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(path)?).map_err(zip_err)?;
    let mut seen = HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(zip_err)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_owned();
        let source = files
            .get(&name)
            .ok_or_else(|| Error::Command(format!("归档多出 {name}")))?;
        if !seen.insert(name.clone()) || digest(&mut entry)? != digest(File::open(source)?)? {
            return Err(Error::Command(format!(
                "归档条目重复或内容与源文件不一致：{name}"
            )));
        }
    }
    if let Some(missing) = files.keys().find(|name| !seen.contains(*name)) {
        return Err(Error::Command(format!("归档缺少 {missing}")));
    }
    Ok(())
}

fn make_zip(path: &Path, files: &Entries) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    if path.exists() {
        return Err(Error::Command(format!("归档已存在：{}", path.display())));
    }
    let staging = dir.join(format!(".fai-package-{:016x}.tmp", rand::random::<u64>()));
    let file = File::options()
        .write(true)
        .read(true)
        .create_new(true)
        .open(&staging)?;
    let result = (|| {
        let mut zip = zip::ZipWriter::new(file);
        let flags = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (entry, source) in files {
            let mut file = File::open(source)
                .map_err(|err| Error::Io(format!("{}: {err}", source.display())))?;
            #[cfg(not(unix))]
            let permissions = if entry.ends_with(".sh") { 0o755 } else { 0o644 };
            #[cfg(unix)]
            let permissions = {
                use std::os::unix::fs::PermissionsExt;
                file.metadata()?.permissions().mode()
            };
            zip.start_file(entry, flags.unix_permissions(permissions))
                .map_err(zip_err)?;
            io::copy(&mut file, &mut zip)?;
        }
        zip.finish().map_err(zip_err)?.sync_all()?;
        verify(&staging, files)?;
        if path.exists() {
            return Err(Error::Command(format!("归档已存在：{}", path.display())));
        }
        fs::rename(&staging, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result
}

fn out_dir(args: &Args) -> PathBuf {
    args.get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("dist"))
}

pub(super) fn windows(args: &Args) -> Result<i32> {
    let root = repo_root();
    let exe = std::env::current_exe()?;
    let bin = args
        .get("bin_dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe.parent().unwrap_or(Path::new(".")).to_path_buf());
    let mut files = Entries::new();
    for binary in BINARIES {
        let name = format!("{binary}.exe");
        files.insert(name.clone(), bin.join(name));
    }
    for name in [
        "server/config.example.toml",
        "scripts/setup_windows.bat",
        "scripts/start_factorio_rcon.bat",
        "LICENSE",
    ] {
        files.insert(name.into(), root.join(name));
    }
    files.insert(
        "BUILDING.md".into(),
        root.join("docs/BUILDING.md"),
    );
    files.insert(
        "WINDOWS_LAUNCHER.md".into(),
        root.join("docs/WINDOWS_LAUNCHER.md"),
    );
    let mod_dir = mod_src();
    let mut lua = Vec::new();
    walk_files(&mod_dir, &mut lua);
    for path in lua {
        let relative = path.strip_prefix(&mod_dir).unwrap();
        if should_pack_mod(relative) {
            files.insert(
                format!("mod/factorio_ai_bridge/{}", archive_path(relative)?),
                path,
            );
        }
    }
    let name = format!("{PROJECT}-{VERSION}-windows-x64.zip");
    let path = out_dir(args).join(&name);
    make_zip(&path, &files)?;
    let hash = digest(File::open(&path)?)?;
    atomic_write_text(
        &path.with_extension("zip.sha256"),
        &format!("{hash}  {name}\n"),
    )?;
    println!("{}", path.display());
    println!("{hash}  {name}");
    Ok(0)
}

pub(super) fn source(args: &Args) -> Result<i32> {
    let root = repo_root();
    let implicit_output = args.get("out").is_none();
    if !implicit_output && args.get("verify").is_some() {
        return Err(Error::Value("--out 和 --verify 只能选一个".into()));
    }
    let git = std::process::Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&root)
        .output()?;
    if !git.status.success() {
        return Err(Error::Command("打包完整源码需要 Git 工作区".into()));
    }
    let names = std::str::from_utf8(&git.stdout)
        .map_err(|err| Error::Value(format!("Git 文件路径不是 UTF-8：{err}")))?;
    let mut files = Entries::new();
    for name in names.split('\0').filter(|name| !name.is_empty()) {
        let relative = Path::new(name);
        let entry = archive_path(relative)?;
        if SOURCE_FILES.contains(&entry.as_str())
            || entry
                .split_once('/')
                .is_some_and(|(dir, _)| SOURCE_DIRS.contains(&dir))
        {
            files.insert(format!("{PROJECT}/{entry}"), root.join(relative));
        }
    }
    if let Some(zip) = args.get("windows_package") {
        let path = PathBuf::from(zip);
        let file = path
            .file_name()
            .ok_or_else(|| Error::Value("Windows 包缺少文件名".into()))?;
        files.insert(
            format!("{PROJECT}/windows/{}", archive_path(Path::new(file))?),
            path,
        );
    }
    if let Some(path) = args.get("verify") {
        verify(Path::new(path), &files)?;
        println!("{path}: 已核对 {} 个归档文件", files.len());
    } else {
        let path = out_dir(args).join(format!("{PROJECT}-{VERSION}-full.zip"));
        make_zip(&path, &files)?;
        println!("{}", path.display());
    }
    Ok(0)
}
