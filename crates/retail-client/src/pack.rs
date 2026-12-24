//! A folder as a zip, to be sent as one file (Windows, Linux; macOS has
//! `ditto`, which also keeps an app's signature and resource forks).

use std::fs::File;
use std::io;
use std::path::Path;

use zip::write::{SimpleFileOptions, ZipWriter};

/// Zips the folder `dir` into the new file `to`, everything under `root/`.
/// Links stay links (on Windows they are left out), and what is neither a
/// file nor a folder (a socket, a pipe) is left out.
pub fn folder(dir: &Path, root: &str, to: &Path) -> Result<(), String> {
    let out = File::create_new(to).map_err(|e| e.to_string())?;
    let mut zip = ZipWriter::new(io::BufWriter::new(out));
    add(&mut zip, dir, root)?;
    zip.finish()
        .map_err(|e| e.to_string())?
        .into_inner()
        .map_err(|e| e.to_string())?;
    Ok(())
}

type Out = ZipWriter<io::BufWriter<File>>;

fn add(zip: &mut Out, path: &Path, name: &str) -> Result<(), String> {
    // Which of many files it was
    let on = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    // Of the link itself, so a link to a parent does not go round forever
    let meta = std::fs::symlink_metadata(path).map_err(|e| on(&e))?;
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        // Better takes longer than sending the few percent it saves
        .compression_level(Some(3))
        .large_file(meta.len() >= u64::from(u32::MAX));
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::PermissionsExt;
        options.unix_permissions(meta.permissions().mode() & 0o777)
    };
    if meta.is_dir() {
        zip.add_directory(name, options).map_err(|e| on(&e))?;
        let mut entries = std::fs::read_dir(path)
            .and_then(Iterator::collect::<io::Result<Vec<_>>>)
            .map_err(|e| on(&e))?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let name = format!("{name}/{}", e.file_name().to_string_lossy());
            add(zip, &e.path(), &name)?;
        }
    } else if meta.is_file() {
        let mut file = File::open(path).map_err(|e| on(&e))?;
        zip.start_file(name, options).map_err(|e| on(&e))?;
        io::copy(&mut file, zip).map_err(|e| on(&e))?;
    } else if cfg!(unix) && meta.is_symlink() {
        let target = std::fs::read_link(path).map_err(|e| on(&e))?;
        zip.add_symlink(name, target.to_string_lossy(), options)
            .map_err(|e| on(&e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_folder_comes_back_whole() {
        let base = std::env::temp_dir().join(format!("retail-pack-{}", std::process::id()));
        let dir = base.join("사진");
        std::fs::create_dir_all(dir.join("빈 폴더")).unwrap();
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        let data: Vec<u8> = (0..500_000u32)
            .map(|i| (i.wrapping_mul(i) % 253) as u8)
            .collect();
        std::fs::write(dir.join("a/b/큰 파일.bin"), &data).unwrap();
        std::fs::write(dir.join(".hidden"), b"").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("..", dir.join("a/loop")).unwrap();
            // Opening it would wait forever
            let _pipe = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        }
        let to = base.join("사진.zip");
        folder(&dir, "사진", &to).unwrap();
        assert!(folder(&dir, "사진", &to).is_err(), "never over a file");

        let mut z = zip::ZipArchive::new(File::open(&to).unwrap()).unwrap();
        let mut names: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
        names.sort();
        let mut want = vec![
            "사진/",
            "사진/.hidden",
            "사진/a/",
            "사진/a/b/",
            "사진/a/b/큰 파일.bin",
            "사진/빈 폴더/",
        ];
        if cfg!(unix) {
            want.insert(4, "사진/a/loop");
            want.sort_unstable();
        }
        assert_eq!(names, want);
        let mut got = Vec::new();
        z.by_name("사진/a/b/큰 파일.bin")
            .unwrap()
            .read_to_end(&mut got)
            .unwrap();
        assert!(got == data);
        // The system's own tool reads it too
        #[cfg(target_os = "macos")]
        {
            let out = base.join("out");
            let ditto = std::process::Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .args([&to, &out])
                .status()
                .unwrap();
            assert!(ditto.success());
            assert!(std::fs::read(out.join("사진/a/b/큰 파일.bin")).unwrap() == data);
            assert_eq!(
                std::fs::read_link(out.join("사진/a/loop")).unwrap(),
                Path::new("..")
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
