//! Optional ONNX Runtime provisioning for semantic search.
//!
//! The runtime is the official `onnxruntime` 1.23.2 native library, taken
//! from Microsoft's wheel on PyPI (a wheel is a zip archive; Python is not
//! used at runtime). Both the wheel and the extracted library are pinned by
//! SHA-256. It is installed once per user under `~/.lattice/onnxruntime/` and
//! found there by the daemon when `ORT_DYLIB_PATH` is unset and no library
//! sits beside the executable.

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ONNX_RUNTIME_VERSION: &str = "1.23.2";

/// One platform's pinned runtime source.
#[derive(Debug, Clone, Copy)]
pub struct OnnxRuntimeAsset {
    pub wheel_url: &'static str,
    pub wheel_sha256: &'static str,
    pub wheel_bytes: u64,
    /// The library's path inside the wheel.
    pub member: &'static str,
    pub library_sha256: &'static str,
}

/// The library file name the daemon looks for on this platform.
#[cfg(target_os = "windows")]
pub const ONNX_RUNTIME_LIBRARY_NAME: &str = "onnxruntime.dll";
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub const ONNX_RUNTIME_LIBRARY_NAME: &str = "libonnxruntime.so";
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub const ONNX_RUNTIME_LIBRARY_NAME: &str = "libonnxruntime.dylib";

/// Hashes from `https://pypi.org/pypi/onnxruntime/1.23.2/json` (wheels) and
/// from the libraries extracted from those wheels.
pub fn platform_onnx_runtime_asset() -> Option<OnnxRuntimeAsset> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Some(OnnxRuntimeAsset {
            wheel_url: "https://files.pythonhosted.org/packages/1b/9e/f748cd64161213adeef83d0cb16cb8ace1e62fa501033acdd9f9341fff57/onnxruntime-1.23.2-cp312-cp312-macosx_13_0_arm64.whl",
            wheel_sha256: "b8f029a6b98d3cf5be564d52802bb50a8489ab73409fa9db0bf583eabb7c2321",
            wheel_bytes: 17_195_929,
            member: "onnxruntime/capi/libonnxruntime.1.23.2.dylib",
            library_sha256: "92500010659b052368797e30c1841956b0efd699a8061ef8b3b25f27449c86e7",
        });
    }
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return Some(OnnxRuntimeAsset {
            wheel_url: "https://files.pythonhosted.org/packages/91/9d/a81aafd899b900101988ead7fb14974c8a58695338ab6a0f3d6b0100f30b/onnxruntime-1.23.2-cp312-cp312-macosx_13_0_x86_64.whl",
            wheel_sha256: "218295a8acae83905f6f1aed8cacb8e3eb3bd7513a13fe4ba3b2664a19fc4a6b",
            wheel_bytes: 19_157_705,
            member: "onnxruntime/capi/libonnxruntime.1.23.2.dylib",
            library_sha256: "41e7960eccef34f60ca21d091d37bc97d0e70a0b4ce902babf5f795a76e1af74",
        });
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Some(OnnxRuntimeAsset {
            wheel_url: "https://files.pythonhosted.org/packages/ef/88/9cc25d2bafe6bc0d4d3c1db3ade98196d5b355c0b273e6a5dc09c5d5d0d5/onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
            wheel_sha256: "0f9b4ae77f8e3c9bee50c27bc1beede83f786fe1d52e99ac85aa8d65a01e9b77",
            wheel_bytes: 17_382_649,
            member: "onnxruntime/capi/libonnxruntime.so.1.23.2",
            library_sha256: "718c3fb0785d5ea06061b92c32ce4ad35be1bd4c71ae6192efe06f1ab21f0f8a",
        });
    }
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        return Some(OnnxRuntimeAsset {
            wheel_url: "https://files.pythonhosted.org/packages/3c/35/4e40f2fba272a6698d62be2cd21ddc3675edfc1a4b9ddefcc4648f115315/onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_aarch64.manylinux_2_28_aarch64.whl",
            wheel_sha256: "76ff670550dc23e58ea9bc53b5149b99a44e63b34b524f7b8547469aaa0dcb8c",
            wheel_bytes: 15_226_915,
            member: "onnxruntime/capi/libonnxruntime.so.1.23.2",
            library_sha256: "ab8c4363e06ac80b3d1279ea55ebea44e906c5b131ba783ff684a067540c0e94",
        });
    }
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        return Some(OnnxRuntimeAsset {
            wheel_url: "https://files.pythonhosted.org/packages/c0/b4/569d298f9fc4d286c11c45e85d9ffa9e877af12ace98af8cab52396e8f46/onnxruntime-1.23.2-cp312-cp312-win_amd64.whl",
            wheel_sha256: "25de5214923ce941a3523739d34a520aac30f21e631de53bba9174dc9c004435",
            wheel_bytes: 13_470_528,
            member: "onnxruntime/capi/onnxruntime.dll",
            library_sha256: "462ea8e85b881b26388c595f96b1b9b39e57565aa4725fe29136695c1ead179f",
        });
    }
    None
}

/// Where the shared runtime is installed: `LATTICE_ONNX_RUNTIME_DIR`, else
/// `~/.lattice/onnxruntime/<version>/`.
pub fn shared_onnx_runtime_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("LATTICE_ONNX_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| anyhow!("cannot determine a home directory for ONNX Runtime"))?;
    Ok(PathBuf::from(home)
        .join(".lattice")
        .join("onnxruntime")
        .join(ONNX_RUNTIME_VERSION))
}

/// The shared runtime library, if installed.
pub fn shared_onnx_runtime_library() -> Option<PathBuf> {
    let path = shared_onnx_runtime_dir()
        .ok()?
        .join(ONNX_RUNTIME_LIBRARY_NAME);
    path.is_file().then_some(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnnxRuntimeInstallStatus {
    Installed(PathBuf),
    AlreadyInstalled(PathBuf),
}

/// Downloads a URL to a file. A seam so tests stay offline.
pub trait RuntimeDownloader {
    fn download(&self, url: &str, destination: &Path) -> Result<()>;
}

/// Extracts one member of a zip archive to a file. A seam so tests need no
/// archive tool.
pub trait WheelExtractor {
    fn extract(&self, archive: &Path, member: &str, destination: &Path) -> Result<()>;
}

#[derive(Debug, Default)]
pub struct CurlDownloader;

impl RuntimeDownloader for CurlDownloader {
    fn download(&self, url: &str, destination: &Path) -> Result<()> {
        let status = Command::new("curl")
            .args(["--fail", "--location", "--silent", "--show-error"])
            .arg("--output")
            .arg(destination)
            .arg(url)
            .status()
            .context("start curl to download ONNX Runtime")?;
        if !status.success() {
            bail!("curl failed while downloading `{url}` ({status})");
        }
        Ok(())
    }
}

/// `unzip` on Unix; the bsdtar shipped with Windows 10+ elsewhere. Only the
/// named member is written; its hash is checked afterwards.
#[derive(Debug, Default)]
pub struct SystemWheelExtractor;

impl WheelExtractor for SystemWheelExtractor {
    fn extract(&self, archive: &Path, member: &str, destination: &Path) -> Result<()> {
        let output = if cfg!(windows) {
            Command::new("tar")
                .arg("-xOf")
                .arg(archive)
                .arg(member)
                .output()
        } else {
            Command::new("unzip")
                .arg("-p")
                .arg(archive)
                .arg(member)
                .output()
        }
        .context("start the archive tool to extract ONNX Runtime")?;
        if !output.status.success() || output.stdout.is_empty() {
            bail!(
                "could not extract `{member}` from the ONNX Runtime wheel ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        fs::write(destination, &output.stdout)
            .with_context(|| format!("write `{}`", destination.display()))
    }
}

/// Install the pinned runtime for this platform under the shared directory.
pub fn install_shared_onnx_runtime() -> Result<OnnxRuntimeInstallStatus> {
    let asset = platform_onnx_runtime_asset().ok_or_else(|| {
        anyhow!(
            "no pinned ONNX Runtime build for this platform ({}-{}); install ONNX Runtime {} yourself and set ORT_DYLIB_PATH",
            std::env::consts::OS,
            std::env::consts::ARCH,
            ONNX_RUNTIME_VERSION
        )
    })?;
    install_onnx_runtime_at(
        &shared_onnx_runtime_dir()?,
        &asset,
        &CurlDownloader,
        &SystemWheelExtractor,
    )
}

/// Download, verify, extract, verify, then activate with a rename, so a
/// failed or interrupted install never leaves a partial library in place.
pub fn install_onnx_runtime_at(
    directory: &Path,
    asset: &OnnxRuntimeAsset,
    downloader: &dyn RuntimeDownloader,
    extractor: &dyn WheelExtractor,
) -> Result<OnnxRuntimeInstallStatus> {
    let library = directory.join(ONNX_RUNTIME_LIBRARY_NAME);
    if library.is_file() && sha256_file(&library)?.eq_ignore_ascii_case(asset.library_sha256) {
        return Ok(OnnxRuntimeInstallStatus::AlreadyInstalled(library));
    }
    fs::create_dir_all(directory).with_context(|| format!("create `{}`", directory.display()))?;
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let wheel = directory.join(format!(".onnxruntime-{nonce}.whl"));
    let staged = directory.join(format!(".{ONNX_RUNTIME_LIBRARY_NAME}-{nonce}.staging"));
    let outcome: Result<()> = (|| {
        downloader.download(asset.wheel_url, &wheel)?;
        let actual = sha256_file(&wheel)?;
        if !actual.eq_ignore_ascii_case(asset.wheel_sha256) {
            bail!(
                "ONNX Runtime wheel failed checksum verification (expected {}, got {actual})",
                asset.wheel_sha256
            );
        }
        extractor.extract(&wheel, asset.member, &staged)?;
        let actual = sha256_file(&staged)?;
        if !actual.eq_ignore_ascii_case(asset.library_sha256) {
            bail!(
                "extracted ONNX Runtime library failed checksum verification (expected {}, got {actual})",
                asset.library_sha256
            );
        }
        fs::rename(&staged, &library)
            .with_context(|| format!("activate ONNX Runtime at `{}`", library.display()))?;
        Ok(())
    })();
    let _ = fs::remove_file(&wheel);
    let _ = fs::remove_file(&staged);
    outcome?;
    Ok(OnnxRuntimeInstallStatus::Installed(library))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("open `{}`", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read `{}`", path.display()))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Bytes(Vec<u8>, RefCell<usize>);
    impl RuntimeDownloader for Bytes {
        fn download(&self, _url: &str, destination: &Path) -> Result<()> {
            *self.1.borrow_mut() += 1;
            fs::write(destination, &self.0)?;
            Ok(())
        }
    }
    struct Library(Vec<u8>);
    impl WheelExtractor for Library {
        fn extract(&self, _archive: &Path, _member: &str, destination: &Path) -> Result<()> {
            fs::write(destination, &self.0)?;
            Ok(())
        }
    }
    fn sha(bytes: &[u8]) -> &'static str {
        Box::leak(format!("{:x}", Sha256::digest(bytes)).into_boxed_str())
    }
    fn asset(wheel: &[u8], library: &[u8]) -> OnnxRuntimeAsset {
        OnnxRuntimeAsset {
            wheel_url: "https://example.invalid/ort.whl",
            wheel_sha256: sha(wheel),
            wheel_bytes: wheel.len() as u64,
            member: "onnxruntime/capi/lib",
            library_sha256: sha(library),
        }
    }

    #[test]
    fn a_verified_runtime_is_installed_once() {
        let dir = tempfile::tempdir().unwrap();
        let asset = asset(b"wheel", b"library");
        let download = Bytes(b"wheel".to_vec(), RefCell::new(0));
        let installed =
            install_onnx_runtime_at(dir.path(), &asset, &download, &Library(b"library".to_vec()))
                .unwrap();
        let library = dir.path().join(ONNX_RUNTIME_LIBRARY_NAME);
        assert_eq!(
            installed,
            OnnxRuntimeInstallStatus::Installed(library.clone())
        );
        assert_eq!(fs::read(&library).unwrap(), b"library");
        let again =
            install_onnx_runtime_at(dir.path(), &asset, &download, &Library(b"library".to_vec()))
                .unwrap();
        assert_eq!(again, OnnxRuntimeInstallStatus::AlreadyInstalled(library));
        assert_eq!(*download.1.borrow(), 1, "not downloaded again");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers.len(),
            1,
            "no wheel or staging files left: {leftovers:?}"
        );
    }

    #[test]
    fn a_tampered_wheel_or_library_is_refused_and_nothing_is_activated() {
        let dir = tempfile::tempdir().unwrap();
        let asset = asset(b"wheel", b"library");
        let error = install_onnx_runtime_at(
            dir.path(),
            &asset,
            &Bytes(b"other wheel".to_vec(), RefCell::new(0)),
            &Library(b"library".to_vec()),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("wheel failed checksum"),
            "{error}"
        );
        let error = install_onnx_runtime_at(
            dir.path(),
            &asset,
            &Bytes(b"wheel".to_vec(), RefCell::new(0)),
            &Library(b"other library".to_vec()),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("library failed checksum"),
            "{error}"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn supported_platforms_have_a_pinned_runtime() {
        if cfg!(any(
            all(
                target_os = "macos",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ),
            all(
                target_os = "linux",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ),
            all(target_os = "windows", target_arch = "x86_64")
        )) {
            let asset = platform_onnx_runtime_asset().expect("pinned asset");
            assert_eq!(asset.wheel_sha256.len(), 64);
            assert_eq!(asset.library_sha256.len(), 64);
            assert!(asset
                .wheel_url
                .starts_with("https://files.pythonhosted.org/"));
        }
    }
}
