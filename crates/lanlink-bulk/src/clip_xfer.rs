//! 富剪贴板（PNG 图片 / 文件及文件夹）的 bulk 流式收发引擎。
//!
//! 双方都必须在握手里声明 `clip_bulk = true` 才会走这条通道，老版本对端
//! 只会收到纯文本 `C2H::Clip` / `H2C::Clip`，保持 100% 向后兼容。

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use lanlink_protocol::bulk::{BulkKind, CHUNK};
use lanlink_protocol::msg::{ClipBulkKind, ClipBulkOffer, ClipFileEntry};

use crate::Stream;

/// 控制端发起的富剪贴板 bulk 流起始 ID（避开普通文件/端口映射及被控端 ID 段）。
pub const CLIENT_CLIP_ID_START: u32 = 0x8000_0001;
/// 被控端发起的富剪贴板 bulk 流起始 ID。
pub const HOST_CLIP_ID_START: u32 = 0xC000_0001;

pub const MAX_CLIP_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_CLIP_FILES_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_CLIP_FILES_COUNT: usize = 10_000;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// 本地待发送文件条目，顺序与 [`ClipBulkOffer::entries`] 中 `is_dir == false` 的项一一对应。
#[derive(Debug, Clone)]
pub struct LocalSourceFile {
    pub abs_path: PathBuf,
    pub size: u64,
}

/// 严格校验来自对端的相对路径，阻止路径穿越与非法分隔符。
pub fn validate_rel_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() {
        return Err("相对路径为空".to_string());
    }
    if rel.starts_with('/') || rel.contains('\\') || rel.contains(':') || rel.contains('\0') {
        return Err(format!("非法相对路径: {rel:?}"));
    }
    if rel.chars().any(|c| c.is_control()) {
        return Err(format!("相对路径包含控制字符: {rel:?}"));
    }
    let mut saw_normal = false;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(s) => {
                if s.is_empty() {
                    return Err(format!("相对路径含空段: {rel:?}"));
                }
                saw_normal = true;
            }
            _ => return Err(format!("相对路径含越界段: {rel:?}")),
        }
    }
    if !saw_normal {
        return Err(format!("相对路径无效: {rel:?}"));
    }
    Ok(())
}

/// 生成不冲突的顶层文件/目录名（例如复制来自不同目录的两个同名文件 `a.txt`）。
fn unique_top_name(raw: &str, used: &mut HashSet<String>) -> String {
    let base = if raw.is_empty() { "item" } else { raw };
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let (stem, ext) = match base.rfind('.') {
        Some(idx) if idx > 0 => (&base[..idx], &base[idx..]),
        _ => (base, ""),
    };
    let mut n = 2usize;
    loop {
        let cand = format!("{stem} ({n}){ext}");
        if used.insert(cand.clone()) {
            return cand;
        }
        n += 1;
    }
}

/// 扫描本地文件/文件夹列表，构造 `ClipBulkOffer` 与发送顺序清单。
///
/// 跳过符号链接（避免死循环或目录逃逸），强制校验总字节数与条目数上限。
pub fn prepare_files_offer(
    id: u32,
    paths: &[PathBuf],
    max_bytes: u64,
    max_files: usize,
) -> Result<(ClipBulkOffer, Vec<LocalSourceFile>), String> {
    if paths.is_empty() {
        return Err("文件列表为空".to_string());
    }
    let mut entries = Vec::new();
    let mut sources = Vec::new();
    let mut total_bytes = 0u64;
    let mut used_top = HashSet::new();

    for path in paths {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let raw_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if raw_name.is_empty() {
            continue;
        }
        let top_name = unique_top_name(&raw_name, &mut used_top);
        validate_rel_path(&top_name)?;

        walk_path(
            path,
            &top_name,
            &meta,
            max_bytes,
            max_files,
            &mut total_bytes,
            &mut entries,
            &mut sources,
        )?;
    }

    if entries.is_empty() {
        return Err("没有可同步的常规文件或文件夹".to_string());
    }

    Ok((
        ClipBulkOffer {
            id,
            kind: ClipBulkKind::Files,
            total_bytes,
            entries,
        },
        sources,
    ))
}

#[allow(clippy::too_many_arguments)]
fn walk_path(
    abs: &Path,
    rel: &str,
    meta: &std::fs::Metadata,
    max_bytes: u64,
    max_files: usize,
    total_bytes: &mut u64,
    entries: &mut Vec<ClipFileEntry>,
    sources: &mut Vec<LocalSourceFile>,
) -> Result<(), String> {
    if entries.len() >= max_files {
        return Err(format!("剪贴板文件条目超过上限 ({max_files})"));
    }
    if meta.is_dir() {
        entries.push(ClipFileEntry {
            rel_path: rel.to_string(),
            size: 0,
            is_dir: true,
        });
        let rd = std::fs::read_dir(abs).map_err(|e| format!("读取目录失败 {}: {e}", abs.display()))?;
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for item in rd {
            let item = match item {
                Ok(it) => it,
                Err(_) => continue,
            };
            let name = item.file_name().to_string_lossy().into_owned();
            children.push((name, item.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, child_abs) in children {
            let child_meta = match std::fs::symlink_metadata(&child_abs) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if child_meta.file_type().is_symlink() {
                continue;
            }
            let child_rel = format!("{rel}/{name}");
            validate_rel_path(&child_rel)?;
            walk_path(
                &child_abs,
                &child_rel,
                &child_meta,
                max_bytes,
                max_files,
                total_bytes,
                entries,
                sources,
            )?;
        }
        return Ok(());
    }
    if meta.is_file() {
        let size = meta.len();
        *total_bytes = total_bytes
            .checked_add(size)
            .ok_or_else(|| "剪贴板文件总大小溢出".to_string())?;
        if *total_bytes > max_bytes {
            return Err(format!("剪贴板文件总大小超过上限 ({max_bytes} 字节)"));
        }
        entries.push(ClipFileEntry {
            rel_path: rel.to_string(),
            size,
            is_dir: false,
        });
        sources.push(LocalSourceFile {
            abs_path: abs.to_path_buf(),
            size,
        });
    }
    Ok(())
}

/// 校验来自对端的 `ClipBulkOffer` 合法性。
pub fn validate_offer(
    offer: &ClipBulkOffer,
    max_image_bytes: u64,
    max_files_bytes: u64,
    max_files_count: usize,
) -> Result<(), String> {
    match offer.kind {
        ClipBulkKind::ImagePng => {
            if offer.total_bytes == 0 || offer.total_bytes > max_image_bytes {
                return Err(format!("图片大小越界: {} (上限 {max_image_bytes})", offer.total_bytes));
            }
            Ok(())
        }
        ClipBulkKind::Files => {
            if offer.entries.is_empty() {
                return Err("文件 offer 为空".to_string());
            }
            if offer.entries.len() > max_files_count {
                return Err(format!("文件条目过多: {} (上限 {max_files_count})", offer.entries.len()));
            }
            if offer.total_bytes > max_files_bytes {
                return Err(format!("文件总大小越界: {} (上限 {max_files_bytes})", offer.total_bytes));
            }
            let mut sum = 0u64;
            for e in &offer.entries {
                validate_rel_path(&e.rel_path)?;
                if !e.is_dir {
                    sum = sum
                        .checked_add(e.size)
                        .ok_or_else(|| "文件大小总和溢出".to_string())?;
                }
            }
            if sum != offer.total_bytes {
                return Err(format!("文件大小清单不一致: sum={sum} total={}", offer.total_bytes));
            }
            Ok(())
        }
    }
}

/// 将 PNG 图片字节分块发送到 bulk 流并发送 `END`。
pub async fn send_image_stream(mut stream: Stream, png: Vec<u8>) -> Result<(), String> {
    for chunk in png.chunks(CHUNK) {
        stream
            .send_data(chunk)
            .await
            .map_err(|e| format!("发送剪贴板图片失败: {e}"))?;
    }
    stream
        .send_end()
        .await
        .map_err(|e| format!("结束剪贴板图片流失败: {e}"))?;
    Ok(())
}

/// 将文件清单按顺序流式发送到 bulk 流并发送 `END`。
pub async fn send_files_stream(mut stream: Stream, files: Vec<LocalSourceFile>) -> Result<(), String> {
    let mut buf = vec![0u8; CHUNK];
    for item in files {
        let mut f = tokio::fs::File::open(&item.abs_path)
            .await
            .map_err(|e| format!("打开文件失败 {}: {e}", item.abs_path.display()))?;
        let mut left = item.size;
        while left > 0 {
            let want = (left as usize).min(buf.len());
            let n = f
                .read(&mut buf[..want])
                .await
                .map_err(|e| format!("读取文件失败 {}: {e}", item.abs_path.display()))?;
            if n == 0 {
                return Err(format!("文件在传输期间变短: {}", item.abs_path.display()));
            }
            stream
                .send_data(&buf[..n])
                .await
                .map_err(|e| format!("发送剪贴板文件失败: {e}"))?;
            left -= n as u64;
        }
    }
    stream
        .send_end()
        .await
        .map_err(|e| format!("结束剪贴板文件流失败: {e}"))?;
    Ok(())
}

/// 从 bulk 流完整接收 PNG 图片并校验长度与魔数。
pub async fn recv_image_stream(
    mut stream: Stream,
    expected_bytes: u64,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    if expected_bytes == 0 || expected_bytes > max_bytes {
        return Err(format!("图片大小越界: {expected_bytes}"));
    }
    let mut out = Vec::with_capacity(expected_bytes.min(4 * 1024 * 1024) as usize);
    while let Some(frame) = stream.recv().await {
        match frame.kind {
            BulkKind::End => break,
            BulkKind::Credit => continue,
            BulkKind::Data => {
                if out.len() as u64 + frame.data.len() as u64 > max_bytes {
                    return Err("接收图片超过大小上限".to_string());
                }
                out.extend_from_slice(&frame.data);
            }
        }
    }
    if out.len() as u64 != expected_bytes {
        return Err(format!("接收图片长度不符: got={} expect={expected_bytes}", out.len()));
    }
    if !out.starts_with(PNG_MAGIC) {
        return Err("接收到的剪贴板图片不是有效 PNG".to_string());
    }
    Ok(out)
}

/// 从 bulk 流接收文件/文件夹到临时缓存目录，返回有序的顶层路径列表。
/// 若中途出错或被截断，自动删除本次暂存目录。
pub async fn recv_files_stream(
    mut stream: Stream,
    offer: &ClipBulkOffer,
    staging_root: &Path,
    max_bytes: u64,
    max_files: usize,
) -> Result<Vec<PathBuf>, String> {
    validate_offer(offer, MAX_CLIP_IMAGE_BYTES, max_bytes, max_files)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session_dir = staging_root.join(format!("{ts}_{}", offer.id));
    tokio::fs::create_dir_all(&session_dir)
        .await
        .map_err(|e| format!("创建剪贴板缓存目录失败 {}: {e}", session_dir.display()))?;

    let res = recv_files_into(&mut stream, offer, &session_dir).await;
    if res.is_err() {
        let _ = tokio::fs::remove_dir_all(&session_dir).await;
    }
    res
}

async fn recv_files_into(
    stream: &mut Stream,
    offer: &ClipBulkOffer,
    session_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut top_paths = Vec::new();
    let mut seen_top = HashSet::new();
    let mut pending = Bytes::new();
    let mut stream_eof = false;

    for entry in &offer.entries {
        let target = session_dir.join(&entry.rel_path);
        let top = entry
            .rel_path
            .split('/')
            .next()
            .unwrap_or(&entry.rel_path)
            .to_string();
        if seen_top.insert(top.clone()) {
            top_paths.push(session_dir.join(top));
        }
        if entry.is_dir {
            tokio::fs::create_dir_all(&target)
                .await
                .map_err(|e| format!("创建目录失败 {}: {e}", target.display()))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建父目录失败 {}: {e}", parent.display()))?;
        }
        let mut f = tokio::fs::File::create(&target)
            .await
            .map_err(|e| format!("创建文件失败 {}: {e}", target.display()))?;
        let mut left = entry.size;
        while left > 0 {
            if pending.is_empty() {
                if stream_eof {
                    return Err(format!("文件流提前结束: {}", entry.rel_path));
                }
                match stream.recv().await {
                    Some(frame) => match frame.kind {
                        BulkKind::Data => pending = frame.data,
                        BulkKind::Credit => continue,
                        BulkKind::End => {
                            return Err(format!("文件流提前结束: {}", entry.rel_path));
                        }
                    },
                    None => {
                        return Err(format!("文件流提前断开: {}", entry.rel_path));
                    }
                }
            }
            let take = (left as usize).min(pending.len());
            let slice = pending.split_to(take);
            f.write_all(&slice)
                .await
                .map_err(|e| format!("写入文件失败 {}: {e}", target.display()))?;
            left -= take as u64;
        }
        f.flush()
            .await
            .map_err(|e| format!("刷盘失败 {}: {e}", target.display()))?;
    }

    // 排空尾部可能残留的空帧并确认确实到达 END。
    while !stream_eof {
        match stream.recv().await {
            Some(frame) => match frame.kind {
                BulkKind::End => stream_eof = true,
                BulkKind::Credit => {}
                BulkKind::Data if !frame.data.is_empty() => {
                    return Err(format!("文件流包含多余数据: {} 字节", frame.data.len()));
                }
                BulkKind::Data => {}
            },
            None => stream_eof = true,
        }
    }

    Ok(top_paths)
}

/// 剪贴板接收文件的默认临时根目录。
///
/// Windows 上若运行在 `LocalSystem` 服务进程（`TEMP` 指向 `\Windows\Temp`），
/// 普通桌面用户在资源管理器中粘贴时可能没有读取权限，因此统一落到 `C:\ProgramData\lanlink\clip-cache`。
pub fn default_staging_root() -> PathBuf {
    #[cfg(windows)]
    {
        let tmp = std::env::temp_dir();
        let tmp_lower = tmp.to_string_lossy().to_ascii_lowercase();
        let user = std::env::var("USERNAME").unwrap_or_default();
        let is_system = user.eq_ignore_ascii_case("SYSTEM")
            || user.ends_with('$')
            || tmp_lower.contains(r"\windows\temp");
        if is_system {
            return PathBuf::from(r"C:\ProgramData\lanlink\clip-cache");
        }
        return tmp.join("lanlink-clip");
    }
    #[cfg(not(windows))]
    {
        let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
        std::env::temp_dir().join(format!("lanlink-clip-{user}"))
    }
}

/// 尽力清理过期的剪贴板临时缓存目录（失败静默跳过，不干扰会话）。
pub fn cleanup_old_staging(root: &Path, max_age: Duration) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let expired = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|age| age > max_age)
            .unwrap_or(false);
        if expired {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{spawn_windowed, STREAM_WINDOW};

    fn test_tmp(label: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("lanlink_clip_xfer_test_{label}_{ts}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_rel_path_rejects_traversal() {
        assert!(validate_rel_path("a.txt").is_ok());
        assert!(validate_rel_path("dir/中文/b.bin").is_ok());
        for bad in ["", "/etc/passwd", "../evil", "a/../b", r"a\b", "C:a", "a\0b", "."] {
            assert!(validate_rel_path(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[tokio::test]
    async fn image_stream_roundtrip() {
        let (a, b) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let m1 = spawn_windowed(ar, aw, Some(STREAM_WINDOW));
        let m2 = spawn_windowed(br, bw, Some(STREAM_WINDOW));

        let mut png = PNG_MAGIC.to_vec();
        png.extend(vec![0xAB; 200_000]);

        let s_tx = m1.register(CLIENT_CLIP_ID_START).unwrap();
        let s_rx = m2.register(CLIENT_CLIP_ID_START).unwrap();
        let expect_len = png.len() as u64;
        let sent = png.clone();
        let tx_task = tokio::spawn(async move { send_image_stream(s_tx, sent).await });
        let got = recv_image_stream(s_rx, expect_len, MAX_CLIP_IMAGE_BYTES)
            .await
            .expect("recv_image_stream failed");
        tx_task.await.unwrap().expect("send_image_stream failed");
        assert_eq!(got, png);
    }

    #[tokio::test]
    async fn files_and_nested_dir_roundtrip() {
        let root = test_tmp("files");
        let src_dir = root.join("src");
        let sub = src_dir.join("folder").join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let f1 = src_dir.join("单文件.txt");
        let f2 = src_dir.join("folder").join("a.bin");
        let f3 = sub.join("b.bin");
        std::fs::write(&f1, b"hello clip files").unwrap();
        std::fs::write(&f2, vec![7u8; 150_000]).unwrap();
        std::fs::write(&f3, b"nested").unwrap();

        let (offer, sources) = prepare_files_offer(
            HOST_CLIP_ID_START,
            &[f1.clone(), src_dir.join("folder")],
            MAX_CLIP_FILES_BYTES,
            MAX_CLIP_FILES_COUNT,
        )
        .expect("prepare_files_offer failed");

        let (a, b) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let m1 = spawn_windowed(ar, aw, Some(STREAM_WINDOW));
        let m2 = spawn_windowed(br, bw, Some(STREAM_WINDOW));

        let s_tx = m1.register(offer.id).unwrap();
        let s_rx = m2.register(offer.id).unwrap();
        let stage = root.join("stage");
        let offer_rx = offer.clone();
        let tx_task = tokio::spawn(async move { send_files_stream(s_tx, sources).await });
        let top = recv_files_stream(
            s_rx,
            &offer_rx,
            &stage,
            MAX_CLIP_FILES_BYTES,
            MAX_CLIP_FILES_COUNT,
        )
        .await
        .expect("recv_files_stream failed");
        tx_task.await.unwrap().expect("send_files_stream failed");

        assert_eq!(top.len(), 2);
        assert_eq!(std::fs::read(&top[0]).unwrap(), b"hello clip files");
        assert_eq!(std::fs::read(top[1].join("a.bin")).unwrap(), vec![7u8; 150_000]);
        assert_eq!(std::fs::read(top[1].join("nested").join("b.bin")).unwrap(), b"nested");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn truncated_files_stream_cleans_up_staging() {
        let root = test_tmp("trunc");
        let stage = root.join("stage");
        let offer = ClipBulkOffer {
            id: 0x8000_0099,
            kind: ClipBulkKind::Files,
            total_bytes: 100,
            entries: vec![ClipFileEntry {
                rel_path: "big.bin".into(),
                size: 100,
                is_dir: false,
            }],
        };

        let (a, b) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let m1 = spawn_windowed(ar, aw, Some(STREAM_WINDOW));
        let m2 = spawn_windowed(br, bw, Some(STREAM_WINDOW));

        let mut s_tx = m1.register(offer.id).unwrap();
        let s_rx = m2.register(offer.id).unwrap();
        let tx_task = tokio::spawn(async move {
            s_tx.send_data(&[1, 2, 3]).await.unwrap();
            s_tx.send_end().await.unwrap();
        });
        let err = recv_files_stream(s_rx, &offer, &stage, MAX_CLIP_FILES_BYTES, MAX_CLIP_FILES_COUNT)
            .await
            .unwrap_err();
        tx_task.await.unwrap();
        assert!(err.contains("提前"), "unexpected error: {err}");
        let leftovers: Vec<_> = std::fs::read_dir(&stage).unwrap().collect();
        assert!(leftovers.is_empty(), "partial staging dir should be removed");

        let _ = std::fs::remove_dir_all(&root);
    }
}
