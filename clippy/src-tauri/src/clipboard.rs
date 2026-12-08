use tauri::AppHandle;
use tauri_plugin_shell::process::CommandEvent;
use tauri_plugin_shell::ShellExt;

/// Copy a single frame at `time_secs` to the OS clipboard as a raster image.
/// Uses ffmpeg's rawvideo+rgba pipe so we don't need a PNG decoder in-process —
/// arboard takes raw RGBA bytes directly.
#[tauri::command]
pub async fn copy_frame_to_clipboard(
    app: AppHandle,
    src_path: String,
    time_secs: f64,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("invalid source dimensions".into());
    }
    let sidecar = app.shell().sidecar("ffmpeg").map_err(|e| e.to_string())?;
    // Raw stdout: line mode would split the RGBA frame at every 0x0A/0x0D
    // byte (see probe::decode_peaks).
    let (mut rx, _child) = sidecar
        .set_raw_out(true)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.6}", time_secs),
            "-i",
            &src_path,
            "-frames:v",
            "1",
            "-vsync",
            "0",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .spawn()
        .map_err(|e| e.to_string())?;

    let expected_bytes = (width as usize) * (height as usize) * 4;
    let mut buf: Vec<u8> = Vec::with_capacity(expected_bytes);
    let mut stderr_buf = String::new();
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(b) => buf.extend_from_slice(&b),
            CommandEvent::Stderr(b) => stderr_buf.push_str(&String::from_utf8_lossy(&b)),
            CommandEvent::Terminated(payload) => {
                if payload.code != Some(0) {
                    return Err(format!(
                        "frame extract failed (code {:?}): {}",
                        payload.code, stderr_buf
                    ));
                }
                break;
            }
            _ => {}
        }
    }
    if buf.len() != expected_bytes {
        return Err(format!(
            "raw RGBA pipe returned {} bytes, expected {}",
            buf.len(),
            expected_bytes
        ));
    }
    // arboard's set_image consumes the buffer. Done on a blocking task because
    // Windows clipboard APIs aren't async-friendly.
    let w = width as usize;
    let h = height as usize;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
        let img = arboard::ImageData {
            width: w,
            height: h,
            bytes: std::borrow::Cow::Owned(buf),
        };
        cb.set_image(img).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Put files on the clipboard the way Explorer's Copy does (CF_HDROP), so a
/// Ctrl+V in Discord — or a folder — pastes the files themselves. Paths that
/// don't exist are skipped; it fails only if none do.
#[tauri::command]
pub async fn copy_files_to_clipboard(paths: Vec<String>) -> Result<(), String> {
    if paths.is_empty() {
        return Err("no files to copy".into());
    }
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
        cb.set().file_list(&paths).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Save a single frame at `time_secs` as a PNG at source resolution.
#[tauri::command]
pub async fn export_frame_png(
    app: AppHandle,
    src_path: String,
    time_secs: f64,
    output_path: String,
) -> Result<(), String> {
    let sidecar = app.shell().sidecar("ffmpeg").map_err(|e| e.to_string())?;
    let (mut rx, _child) = sidecar
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.6}", time_secs),
            "-i",
            &src_path,
            "-frames:v",
            "1",
            "-vsync",
            "0",
            "-q:v",
            "1",
            &output_path,
        ])
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stderr_buf = String::new();
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stderr(b) => stderr_buf.push_str(&String::from_utf8_lossy(&b)),
            CommandEvent::Terminated(payload) => {
                if payload.code != Some(0) {
                    return Err(format!(
                        "frame export failed (code {:?}): {}",
                        payload.code, stderr_buf
                    ));
                }
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Replaces whatever is on the clipboard, so it's ignored by default:
    /// `cargo test --lib copies_files -- --ignored`.
    #[test]
    #[ignore]
    fn copies_files_as_a_file_list() {
        let p = std::env::temp_dir().join("clippy-clipboard-test.mp4");
        std::fs::write(&p, b"x").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(super::copy_files_to_clipboard(vec![p
            .to_string_lossy()
            .into_owned()]))
            .unwrap();
        let back = arboard::Clipboard::new()
            .unwrap()
            .get()
            .file_list()
            .unwrap();
        // A plain C:\ path, not \\?\-prefixed — some paste targets reject those.
        assert_eq!(back, std::slice::from_ref(&p));
        let _ = std::fs::remove_file(&p);
    }
}
