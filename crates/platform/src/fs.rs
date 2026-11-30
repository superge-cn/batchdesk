//! std::fs implementation of the kernel `FsAdapter` port for the CLI slice.

use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kernel::error::KernelError;
use kernel::fs::{
    CaseSense, ConflictPolicy, DirEntryInfo, EntryAttrs, EntryKind, FsAdapter, MediumKind,
    PathOutcome, PathOutcomeKind, RewriteCallback, ScanFilter, StatInfo,
};

pub struct CliFsAdapter {
    quarantine_dir: Option<PathBuf>,
    counter: AtomicU64,
}

/// 流式读取与写缓冲的块大小（与区间复制一致：64 KiB），全模块单点定义。
pub(crate) const STREAM_CHUNK_BYTES: usize = 64 * 1024;

impl CliFsAdapter {
    pub fn new(quarantine_dir: Option<PathBuf>) -> Self {
        Self {
            quarantine_dir,
            counter: AtomicU64::new(0),
        }
    }

    fn next_id(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed)
    }

    fn resolve_target(
        &self,
        from: &Path,
        to: &Path,
        policy: ConflictPolicy,
    ) -> Result<Option<PathBuf>, KernelError> {
        if !path_exists(to) || from == to {
            return Ok(Some(to.to_path_buf()));
        }
        match policy {
            ConflictPolicy::Skip => Ok(None),
            ConflictPolicy::Overwrite => Ok(Some(to.to_path_buf())),
            ConflictPolicy::Sequence => {
                let parent = to.parent().unwrap_or_else(|| Path::new(""));
                let stem = to
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or("file");
                let extension = to.extension().and_then(|value| value.to_str());
                for index in 1.. {
                    let name = match extension {
                        Some(extension) => format!("{stem} ({index}).{extension}"),
                        None => format!("{stem} ({index})"),
                    };
                    let candidate = parent.join(name);
                    if !path_exists(&candidate) {
                        return Ok(Some(candidate));
                    }
                }
                unreachable!("sequence search is unbounded")
            }
        }
    }

    fn move_file(&self, from: &Path, to: &Path) -> Result<(), KernelError> {
        let from = fs_path(from);
        let to = fs_path(to);
        if let Some(parent) = to.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| io_error(&error, &to))?;
            }
        }
        // 不先删目标（D3）：`fs::rename` 在 Windows/Unix 上都可替换既有文件，
        // 先删会把「改名失败」升级成「目标丢失」；跨卷复制也由临时文件做替换。
        match fs::rename(&from, &to) {
            Ok(()) => Ok(()),
            Err(error) if is_cross_device(&error) => {
                // 跨卷移动同样走原子复制（D3）：失败时目标卷上不留半成品。
                self.copy_file_atomic(&from, &to)?;
                fs::remove_file(&from).map_err(|error| {
                    let _ = fs::remove_file(&to);
                    io_error(&error, &from)
                })?;
                Ok(())
            }
            Err(error) => Err(io_error(&error, &from)),
        }
    }

    /// D3：复制到同目录临时文件，完整写入后再改名到目标。
    ///
    /// 这样网络断线、源读取失败或短写只会留下可清理的临时文件（通常连临时文件
    /// 都清理掉了），不会在最终目标路径上留下 0 字节半成品，也不会先删掉既有目标。
    fn copy_file_atomic(&self, from: &Path, to: &Path) -> Result<u64, KernelError> {
        let parent = to
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                KernelError::new("E1003", "target has no parent directory", None, false)
            })?;
        let temp = parent.join(format!(
            ".batchdesk-copy-{}-{}",
            std::process::id(),
            self.next_id()
        ));
        copy_via_temp(from, &temp, to, |source, target| fs::copy(source, target))
    }

    /// 隔离目录内的唯一新路径（`stem.nanos.id` 命名，与 remove_to_quarantine 同式）。
    fn unique_quarantine_path(
        &self,
        quarantine_dir: &Path,
        base_name: &str,
    ) -> Result<PathBuf, KernelError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let stem = Path::new(base_name)
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("file");
        let extension = Path::new(base_name)
            .extension()
            .and_then(|value| value.to_str());
        loop {
            let id = self.next_id();
            let name = match extension {
                Some(extension) => format!("{stem}.{nanos}.{id}.{extension}"),
                None => format!("{stem}.{nanos}.{id}"),
            };
            let candidate = quarantine_dir.join(name);
            if !path_exists(&candidate) {
                return Ok(candidate);
            }
        }
    }
}

/// 本平台的**目标名合法性规则**（设计 04 §2.1）。
///
/// 这是适配层的判断，不是内核的：内核只收到 `NameRules` 值。Windows 拦保留名、
/// `< > : " | ? *`、结尾点/空格；POSIX（Linux/macOS）只拦 `/` 与 NUL。
pub fn name_rules() -> kernel::conflict::NameRules {
    if cfg!(windows) {
        kernel::conflict::NameRules::windows()
    } else {
        kernel::conflict::NameRules::posix()
    }
}

/// 本平台的**大小写敏感能力**（设计 04 §2）。
///
/// Windows 与 macOS 的默认卷都不区分大小写，Linux 区分。这里只做**平台先验**：
/// 大小写敏感的 APFS 卷与开了 casefold 的 ext4 目录不会被识别——按卷探测要传
/// 计划根路径、多一次 stat，留到 macOS/Linux 批次（ADR-0073 §5 记了这条残余）。
pub fn case_sensitivity() -> CaseSense {
    if cfg!(windows) || cfg!(target_os = "macos") {
        CaseSense::CaseInsensitive
    } else {
        CaseSense::Sensitive
    }
}

/// 性能剖析包装（仅 `BATCHDESK_REWRITE_PROF` 开启时用）：把「读盘／落盘」从
/// 「变换」里分出来——变换时间 ≈ 总时间 − 读 − 写。**默认关闭**，不影响任何行为。
struct ProfReader {
    inner: fs::File,
    read: Duration,
    bytes: u64,
}

impl Read for ProfReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let read = self.inner.read(buf)?;
        self.read += started.elapsed();
        self.bytes += read as u64;
        Ok(read)
    }
}

impl Seek for ProfReader {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

struct ProfWriter {
    inner: io::BufWriter<fs::File>,
    write: Duration,
    bytes: u64,
}

impl Write for ProfWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let started = Instant::now();
        let written = self.inner.write(buf)?;
        self.write += started.elapsed();
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl FsAdapter for CliFsAdapter {
    fn is_network_path(&self, path: &str) -> bool {
        kernel::retry::is_network_path(path) || mapped_drive_is_remote(path)
    }

    fn medium_kind(&self, path: &str) -> MediumKind {
        if self.is_network_path(path) {
            return MediumKind::Network;
        }
        volume_seek_penalty(path)
    }

    fn read_bytes(&self, path: &str) -> Result<Vec<u8>, KernelError> {
        fs::read(fs_path(Path::new(path))).map_err(|error| io_error(&error, Path::new(path)))
    }

    fn read_stream(
        &self,
        path: &str,
        read: &mut dyn FnMut(&[u8]) -> Result<(), KernelError>,
    ) -> Result<(), KernelError> {
        let mut file = fs::File::open(fs_path(Path::new(path)))
            .map_err(|error| io_error(&error, Path::new(path)))?;
        let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
        loop {
            let read_bytes = file
                .read(&mut buffer)
                .map_err(|error| io_error(&error, Path::new(path)))?;
            if read_bytes == 0 {
                return Ok(());
            }
            read(&buffer[..read_bytes])?;
        }
    }

    fn open_read_stream(&self, path: &str) -> Result<Box<dyn std::io::Read + Send>, KernelError> {
        let file = fs::File::open(fs_path(Path::new(path)))
            .map_err(|error| io_error(&error, Path::new(path)))?;
        Ok(Box::new(BufReader::new(file)))
    }

    fn write_atomic(&self, path: &str, data: &[u8]) -> Result<(), KernelError> {
        self.write_atomic_with(path, &mut |out| {
            out.write_all(data)
                .map_err(|error| io_error(&error, Path::new(path)))
        })
    }

    fn write_atomic_with(
        &self,
        path: &str,
        write: &mut dyn FnMut(&mut dyn Write) -> Result<(), KernelError>,
    ) -> Result<(), KernelError> {
        let target = fs_path(Path::new(path));
        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                KernelError::new("E1003", "target has no parent directory", None, false)
            })?;
        fs::create_dir_all(parent).map_err(|error| io_error(&error, parent))?;
        let temp = parent.join(format!(
            ".batchdesk-write-{}-{}",
            std::process::id(),
            self.next_id()
        ));
        let file = fs::File::create(&temp).map_err(|error| io_error(&error, &temp))?;
        // 写出侧统一走缓冲：重写器与清单写出器是按行／按匹配写的（一行可能只有几个字节），
        // 直接把裸 File 交给它们＝每行一次 write 系统调用——C-2 实测 2.3–5.6 MiB/s 就是这里，
        // 与体积无关（见 fixtures/bench/results.md R-13／R-18）。缓冲尺寸沿用本模块已有的
        // 流式块大小，不自立新阈值。失败路径 drop(writer) 会把残余缓冲回灌进临时文件，
        // 紧接着临时文件被删除，半成品不会落到目标路径。
        let mut file = io::BufWriter::with_capacity(STREAM_CHUNK_BYTES, file);
        if let Err(error) = write(&mut file) {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        if let Err(error) = file.flush() {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error, &temp));
        }
        drop(file);
        #[cfg(windows)]
        if target.exists() {
            fs::remove_file(&target).map_err(|error| io_error(&error, &target))?;
        }
        fs::rename(&temp, &target).map_err(|error| {
            let _ = fs::remove_file(&temp);
            io_error(&error, &target)
        })
    }

    fn rewrite_atomic_with(
        &self,
        path: &str,
        rewrite: &mut RewriteCallback<'_>,
    ) -> Result<(), KernelError> {
        let temp = self.rewrite_into_temp(path, rewrite)?;
        self.commit_temp(&temp, path)
    }

    /// **并行**版：备份与改写同时跑（都读源文件），**都成功才提交**。
    ///
    /// 语义保持：任一失败 → 临时文件被清理、源文件原样、不提交
    /// （绝不出现「已提交但没有备份」）。返回备份路径。
    fn rewrite_with_backup(
        &self,
        path: &str,
        rewrite: &mut RewriteCallback<'_>,
    ) -> Result<String, KernelError> {
        let outcome: Result<(std::path::PathBuf, String), KernelError> =
            std::thread::scope(|scope| {
                let backup_thread = scope.spawn(|| self.backup_to_quarantine(path));
                let rewrite_thread = scope.spawn(|| self.rewrite_into_temp(path, rewrite));
                // 无论如何都等两个线程收尾，并**在失败时清理已写出的临时文件**
                // （改写线程可能已经写了临时文件，只是还没提交）。
                let rewrite_join = rewrite_thread.join();
                let backup_join = backup_thread.join();
                let temp = match rewrite_join {
                    Ok(Ok(temp)) => Some(temp),
                    Ok(Err(error)) => return Err(error),
                    Err(_) => None,
                };
                let backup = match backup_join {
                    Ok(Ok(backup)) => backup,
                    Ok(Err(error)) => {
                        if let Some(temp) = temp.as_deref() {
                            let _ = fs::remove_file(temp);
                        }
                        return Err(error);
                    }
                    Err(_) => {
                        if let Some(temp) = temp.as_deref() {
                            let _ = fs::remove_file(temp);
                        }
                        return Err(KernelError::new(
                            "E9002",
                            "backup thread panicked",
                            None,
                            true,
                        ));
                    }
                };
                match temp {
                    Some(temp) => Ok((temp, backup)),
                    None => Err(KernelError::new(
                        "E9002",
                        "rewrite thread panicked",
                        None,
                        true,
                    )),
                }
            });
        let (temp_path, backup_path) = outcome?;
        // 两者都成功才提交。
        self.commit_temp(&temp_path, path)?;
        Ok(backup_path)
    }

    fn create_dir(&self, path: &str) -> Result<(), KernelError> {
        fs::create_dir(fs_path(Path::new(path))).map_err(|error| io_error(&error, Path::new(path)))
    }

    fn same_volume(&self, a: &str, b: &str) -> bool {
        crate::preflight::same_volume(Path::new(a), Path::new(b))
    }

    fn remove_file(&self, path: &str) -> Result<(), KernelError> {
        fs::remove_file(fs_path(Path::new(path))).map_err(|error| io_error(&error, Path::new(path)))
    }

    fn create_dir_all(&self, path: &str) -> Result<(), KernelError> {
        fs::create_dir_all(fs_path(Path::new(path)))
            .map_err(|error| io_error(&error, Path::new(path)))
    }

    fn remove_dir_if_empty(&self, path: &str) -> Result<(), KernelError> {
        fs::remove_dir(fs_path(Path::new(path))).map_err(|error| io_error(&error, Path::new(path)))
    }

    fn rename(
        &self,
        from: &str,
        to: &str,
        policy: ConflictPolicy,
    ) -> Result<PathOutcome, KernelError> {
        let from_path = Path::new(from);
        let to_path = Path::new(to);
        if from_path == to_path {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Applied,
                final_path: to.to_string(),
            });
        }
        let Some(target) = self.resolve_target(from_path, to_path, policy)? else {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Skipped,
                final_path: to.to_string(),
            });
        };
        let replaced = path_exists(&target);
        self.move_file(from_path, &target)?;
        Ok(PathOutcome {
            outcome: if replaced {
                PathOutcomeKind::Replaced
            } else {
                PathOutcomeKind::Applied
            },
            final_path: strip_extended_path(&target.to_string_lossy()),
        })
    }

    fn copy(
        &self,
        from: &str,
        to: &str,
        policy: ConflictPolicy,
    ) -> Result<PathOutcome, KernelError> {
        let from_path = Path::new(from);
        let to_path = Path::new(to);
        if from_path == to_path {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Applied,
                final_path: to.to_string(),
            });
        }
        let Some(target) = self.resolve_target(from_path, to_path, policy)? else {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Skipped,
                final_path: to.to_string(),
            });
        };
        let replaced = path_exists(&target);
        // D3：先写同目录临时文件，完整写入后才改名到目标；失败不触碰既有目标。
        self.copy_file_atomic(from_path, &target)?;
        Ok(PathOutcome {
            outcome: if replaced {
                PathOutcomeKind::Replaced
            } else {
                PathOutcomeKind::Applied
            },
            final_path: strip_extended_path(&target.to_string_lossy()),
        })
    }

    fn copy_range_atomic(
        &self,
        source: &str,
        start: u64,
        end: u64,
        target: &str,
        policy: ConflictPolicy,
    ) -> Result<PathOutcome, KernelError> {
        if start >= end {
            return Err(KernelError::new(
                "E1002",
                "split range must be non-empty",
                None,
                false,
            ));
        }
        let from = fs_path(Path::new(source));
        let allocated = fs::metadata(&from)
            .map_err(|error| io_error(&error, Path::new(source)))?
            .len();
        if end > allocated {
            return Err(KernelError::new(
                "E2010",
                "source file shrank since planning; re-plan before applying",
                Some(format!(
                    "{} has {allocated} bytes, part needs up to {end}",
                    source
                )),
                true,
            ));
        }
        let Some(destination) =
            self.resolve_target(Path::new(source), Path::new(target), policy)?
        else {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Skipped,
                final_path: target.to_string(),
            });
        };
        let replaced = path_exists(&destination);
        let destination = fs_path(&destination);
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                KernelError::new("E1003", "target has no parent directory", None, false)
            })?;
        fs::create_dir_all(parent).map_err(|error| io_error(&error, parent))?;
        let temp = parent.join(format!(
            ".batchdesk-split-{}-{}",
            std::process::id(),
            self.next_id()
        ));
        let copied = copy_range_stream(&from, start, end, &temp);
        if let Err(error) = copied {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error, &destination));
        }
        #[cfg(windows)]
        if destination.exists() {
            fs::remove_file(&destination).map_err(|error| io_error(&error, &destination))?;
        }
        if let Err(error) = fs::rename(&temp, &destination) {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error, &destination));
        }
        Ok(PathOutcome {
            outcome: if replaced {
                PathOutcomeKind::Replaced
            } else {
                PathOutcomeKind::Applied
            },
            final_path: strip_extended_path(&destination.to_string_lossy()),
        })
    }

    fn read_ranges(&self, source: &str, ranges: &[(u64, u64)]) -> Result<Vec<u8>, KernelError> {
        if ranges.is_empty() {
            return Err(KernelError::new(
                "E1002",
                "range reads require at least one byte range",
                None,
                false,
            ));
        }
        let from = fs_path(Path::new(source));
        let allocated = fs::metadata(&from)
            .map_err(|error| io_error(&error, Path::new(source)))?
            .len();
        let mut file =
            fs::File::open(&from).map_err(|error| io_error(&error, Path::new(source)))?;
        const READ_CHUNK: usize = 64 * 1024;
        let mut buffer = vec![0u8; READ_CHUNK];
        let mut out = Vec::new();
        for (start, end) in ranges {
            if start >= end {
                return Err(KernelError::new(
                    "E1002",
                    "range read must be non-empty",
                    None,
                    false,
                ));
            }
            if *end > allocated {
                return Err(KernelError::new(
                    "E2010",
                    "source file shrank since planning; re-plan before applying",
                    Some(format!(
                        "{} has {allocated} bytes, range needs up to {end}",
                        source
                    )),
                    true,
                ));
            }
            file.seek(SeekFrom::Start(*start))
                .map_err(|error| io_error(&error, Path::new(source)))?;
            let mut remaining = end - start;
            while remaining > 0 {
                let want = (buffer.len() as u64).min(remaining) as usize;
                let read = file
                    .read(&mut buffer[..want])
                    .map_err(|error| io_error(&error, Path::new(source)))?;
                if read == 0 {
                    return Err(KernelError::new(
                        "E2010",
                        "source file shrank while reading the planned range",
                        None,
                        true,
                    ));
                }
                out.extend_from_slice(&buffer[..read]);
                remaining -= read as u64;
            }
        }
        Ok(out)
    }

    fn read_ranges_stream(
        &self,
        source: &str,
        ranges: &[(u64, u64)],
        read: &mut dyn FnMut(&[u8]) -> Result<(), KernelError>,
    ) -> Result<(), KernelError> {
        // 与 read_ranges 同一套边界校验，只是把「追加到 Vec」换成「边读边回调」，
        // 内存因此是 O(块) 而不是 O(选中区间)（E5 判据①）。
        if ranges.is_empty() {
            return Err(KernelError::new(
                "E1002",
                "range reads require at least one byte range",
                None,
                false,
            ));
        }
        let from = fs_path(Path::new(source));
        let allocated = fs::metadata(&from)
            .map_err(|error| io_error(&error, Path::new(source)))?
            .len();
        let mut file =
            fs::File::open(&from).map_err(|error| io_error(&error, Path::new(source)))?;
        const READ_CHUNK: usize = 64 * 1024;
        let mut buffer = vec![0u8; READ_CHUNK];
        for (start, end) in ranges {
            if start >= end {
                return Err(KernelError::new(
                    "E1002",
                    "range read must be non-empty",
                    None,
                    false,
                ));
            }
            if *end > allocated {
                return Err(KernelError::new(
                    "E2010",
                    "source file shrank since planning; re-plan before applying",
                    Some(format!(
                        "{} has {allocated} bytes, range needs up to {end}",
                        source
                    )),
                    true,
                ));
            }
            file.seek(SeekFrom::Start(*start))
                .map_err(|error| io_error(&error, Path::new(source)))?;
            let mut remaining = end - start;
            while remaining > 0 {
                let want = (buffer.len() as u64).min(remaining) as usize;
                let read_now = file
                    .read(&mut buffer[..want])
                    .map_err(|error| io_error(&error, Path::new(source)))?;
                if read_now == 0 {
                    return Err(KernelError::new(
                        "E2010",
                        "source file shrank while reading the planned range",
                        None,
                        true,
                    ));
                }
                read(&buffer[..read_now])?;
                remaining -= read_now as u64;
            }
        }
        Ok(())
    }

    fn copy_ranges_atomic(
        &self,
        source: &str,
        ranges: &[(u64, u64)],
        prefix: &[u8],
        target: &str,
        policy: ConflictPolicy,
    ) -> Result<PathOutcome, KernelError> {
        if ranges.is_empty() {
            return Err(KernelError::new(
                "E1002",
                "split requires at least one byte range",
                None,
                false,
            ));
        }
        let from = fs_path(Path::new(source));
        let allocated = fs::metadata(&from)
            .map_err(|error| io_error(&error, Path::new(source)))?
            .len();
        for (start, end) in ranges {
            if start >= end {
                return Err(KernelError::new(
                    "E1002",
                    "split range must be non-empty",
                    None,
                    false,
                ));
            }
            if *end > allocated {
                return Err(KernelError::new(
                    "E2010",
                    "source file shrank since planning; re-plan before applying",
                    Some(format!(
                        "{} has {allocated} bytes, part needs up to {end}",
                        source
                    )),
                    true,
                ));
            }
        }
        let Some(destination) =
            self.resolve_target(Path::new(source), Path::new(target), policy)?
        else {
            return Ok(PathOutcome {
                outcome: PathOutcomeKind::Skipped,
                final_path: target.to_string(),
            });
        };
        let replaced = path_exists(&destination);
        let destination = fs_path(&destination);
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                KernelError::new("E1003", "target has no parent directory", None, false)
            })?;
        fs::create_dir_all(parent).map_err(|error| io_error(&error, parent))?;
        let temp = parent.join(format!(
            ".batchdesk-split-{}-{}",
            std::process::id(),
            self.next_id()
        ));
        if let Err(error) = copy_ranges_stream(&from, ranges, prefix, &temp) {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error, &destination));
        }
        #[cfg(windows)]
        if destination.exists() {
            fs::remove_file(&destination).map_err(|error| io_error(&error, &destination))?;
        }
        if let Err(error) = fs::rename(&temp, &destination) {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error, &destination));
        }
        Ok(PathOutcome {
            outcome: if replaced {
                PathOutcomeKind::Replaced
            } else {
                PathOutcomeKind::Applied
            },
            final_path: strip_extended_path(&destination.to_string_lossy()),
        })
    }

    fn move_path(
        &self,
        from: &str,
        to: &str,
        policy: ConflictPolicy,
    ) -> Result<PathOutcome, KernelError> {
        self.rename(from, to, policy)
    }

    fn remove_to_quarantine(&self, path: &str) -> Result<String, KernelError> {
        let quarantine_dir = self.quarantine_dir.as_ref().ok_or_else(|| {
            KernelError::new(
                "E5001",
                "quarantine directory is not configured",
                None,
                false,
            )
        })?;
        fs::create_dir_all(fs_path(quarantine_dir))
            .map_err(|error| io_error(&error, quarantine_dir))?;

        let source = Path::new(path);
        if source.file_name().is_none() {
            return Err(KernelError::new(
                "E1003",
                "source path has no file name",
                None,
                false,
            ));
        }
        let stem = source
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("file");
        let extension = source.extension().and_then(|value| value.to_str());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let target = loop {
            let id = self.next_id();
            let name = match extension {
                Some(extension) => {
                    format!("{stem}.{nanos}.{id}.{extension}")
                }
                None => format!("{stem}.{nanos}.{id}"),
            };
            let candidate = quarantine_dir.join(name);
            if !path_exists(&candidate) {
                break candidate;
            }
        };
        self.move_file(source, &target)?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn backup_to_quarantine(&self, path: &str) -> Result<String, KernelError> {
        let quarantine_dir = self.quarantine_dir.as_ref().ok_or_else(|| {
            KernelError::new(
                "E5001",
                "quarantine directory is not configured",
                None,
                false,
            )
        })?;
        fs::create_dir_all(fs_path(quarantine_dir))
            .map_err(|error| io_error(&error, quarantine_dir))?;
        let source = Path::new(path);
        if source.file_name().is_none() {
            return Err(KernelError::new(
                "E1003",
                "source path has no file name",
                None,
                false,
            ));
        }
        let base_name = source
            .file_name()
            .map(|value| format!("{}.bak", value.to_string_lossy()))
            .unwrap_or_else(|| "file.bak".to_string());
        let target = self.unique_quarantine_path(quarantine_dir, &base_name)?;
        // 备份是复制而非移动（设计 01 §8）：原文件留在原地，撤销时用备份还原。
        // 备份同样走原子复制（D3），失败不在隔离目录里留半截 .bak。
        self.copy_file_atomic(source, &target)?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn quarantine_target_path(&self, file_name: &str) -> Result<String, KernelError> {
        let quarantine_dir = self.quarantine_dir.as_ref().ok_or_else(|| {
            KernelError::new(
                "E5001",
                "quarantine directory is not configured",
                None,
                false,
            )
        })?;
        fs::create_dir_all(fs_path(quarantine_dir))
            .map_err(|error| io_error(&error, quarantine_dir))?;
        let safe_name = Path::new(file_name)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .ok_or_else(|| KernelError::new("E1003", "file name is required", None, false))?;
        let target = self.unique_quarantine_path(quarantine_dir, &safe_name)?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn list_dir(&self, path: &str, filter: &ScanFilter) -> Result<Vec<DirEntryInfo>, KernelError> {
        let root = fs_path(Path::new(path));
        let mut result = Vec::new();
        let mut stack = vec![(root.to_path_buf(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|error| io_error(&error, &dir))?;
            for entry in entries {
                let entry = entry.map_err(|error| io_error(&error, &dir))?;
                let entry_path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let metadata = fs::symlink_metadata(&entry_path)
                    .map_err(|error| io_error(&error, &entry_path))?;
                if !filter.include_hidden && is_hidden(&entry_path, &metadata) {
                    continue;
                }
                let kind = entry_kind(&metadata);
                if kind == EntryKind::Dir {
                    if filter.recursive
                        && filter
                            .max_depth
                            .map(|max_depth| depth < max_depth)
                            .unwrap_or(true)
                    {
                        stack.push((entry_path.clone(), depth + 1));
                    }
                    continue;
                }
                if !filter.extensions.is_empty() {
                    let extension = entry_path
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !filter
                        .extensions
                        .iter()
                        .any(|wanted| wanted.to_ascii_lowercase() == extension)
                    {
                        continue;
                    }
                }
                let entry_attrs = attrs(&metadata, &name);
                result.push(DirEntryInfo {
                    path: strip_extended_path(&entry_path.to_string_lossy()),
                    name,
                    kind,
                    size: metadata.len(),
                    mtime: mtime(&metadata),
                    attrs: entry_attrs,
                });
            }
        }
        result.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(result)
    }

    fn stat(&self, path: &str) -> Result<StatInfo, KernelError> {
        let target = Path::new(path);
        let metadata =
            fs::symlink_metadata(fs_path(target)).map_err(|error| io_error(&error, target))?;
        let name = target
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(StatInfo {
            kind: entry_kind(&metadata),
            size: metadata.len(),
            mtime: mtime(&metadata),
            attrs: attrs(&metadata, &name),
        })
    }

    fn canonicalize(&self, path: &str) -> Result<String, KernelError> {
        canonicalize_display(Path::new(path)).ok_or_else(|| {
            KernelError::new(
                "E2001",
                "cannot canonicalize path",
                Some(path.to_string()),
                false,
            )
        })
    }

    fn case_sensitivity(&self) -> CaseSense {
        case_sensitivity()
    }

    fn name_rules(&self) -> kernel::conflict::NameRules {
        name_rules()
    }

    fn content_hash(&self, path: &str, algorithm: &str) -> Result<Option<String>, KernelError> {
        if algorithm != "blake3" {
            return Ok(None);
        }
        let target = Path::new(path);
        let mut file = fs::File::open(fs_path(target)).map_err(|error| io_error(&error, target))?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| io_error(&error, target))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(Some(hex_encode(hasher.finalize().as_bytes())))
    }
}

impl CliFsAdapter {
    /// 把源文件按回调重写进**临时文件**（不提交）。返回临时文件路径。
    ///
    /// 与 `rewrite_atomic_with` 的唯一区别是**不做原子改名**——供并行版
    /// 「备份与改写同时跑、都成功才提交」使用。
    fn rewrite_into_temp(
        &self,
        path: &str,
        rewrite: &mut RewriteCallback<'_>,
    ) -> Result<std::path::PathBuf, KernelError> {
        let target = fs_path(Path::new(path));
        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                KernelError::new("E1003", "target has no parent directory", None, false)
            })?;
        fs::create_dir_all(parent).map_err(|error| io_error(&error, parent))?;
        let temp = parent.join(format!(
            ".batchdesk-rewrite-{}-{}",
            std::process::id(),
            self.next_id()
        ));
        let reader = fs::File::open(fs_path(Path::new(path)))
            .map_err(|error| io_error(&error, Path::new(path)))?;
        let file = fs::File::create(&temp).map_err(|error| io_error(&error, &temp))?;
        // 同 write_atomic_with：重写器按行／按匹配写出，裸 File 会让每次写都成一次系统调用。
        let file = io::BufWriter::with_capacity(STREAM_CHUNK_BYTES, file);
        // 剖析输出去向：`BATCHDESK_REWRITE_PROF=<path>` 追加到该文件（默认关闭）。
        // 不能走 stderr——夹具常把 stderr 合并进 stdout，会污染 JSON 报告。
        let prof_path = std::env::var_os("BATCHDESK_REWRITE_PROF").map(std::path::PathBuf::from);
        if prof_path.is_some() {
            let mut reader = ProfReader {
                inner: reader,
                read: Duration::ZERO,
                bytes: 0,
            };
            let mut file = ProfWriter {
                inner: file,
                write: Duration::ZERO,
                bytes: 0,
            };
            let started = Instant::now();
            let outcome = rewrite(&mut reader, &mut file);
            let flush_started = Instant::now();
            let flush_outcome = file.inner.flush();
            let flush_elapsed = flush_started.elapsed();
            let total = started.elapsed();
            let line = format!(
                "[rewrite-prof] {} total={:.3}s read={:.3}s/{}B write={:.3}s/{}B flush={:.3}s transform\u{2248}{:.3}s\n",
                path,
                total.as_secs_f64(),
                reader.read.as_secs_f64(),
                reader.bytes,
                file.write.as_secs_f64(),
                file.bytes,
                flush_elapsed.as_secs_f64(),
                total.as_secs_f64()
                    - reader.read.as_secs_f64()
                    - file.write.as_secs_f64()
                    - flush_elapsed.as_secs_f64(),
            );
            if let Some(prof_path) = prof_path.as_ref() {
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(prof_path)
                    .and_then(|mut sink| {
                        use std::io::Write as _;
                        sink.write_all(line.as_bytes())
                    });
            }
            drop(file);
            drop(reader);
            outcome?;
            flush_outcome.map_err(|error| io_error(&error, &temp))?;
        } else {
            let mut file = file;
            let mut reader = reader;
            if let Err(error) = rewrite(&mut reader, &mut file) {
                drop(file);
                drop(reader);
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
            file.flush().map_err(|error| io_error(&error, &temp))?;
            drop(file);
            drop(reader);
        }
        Ok(temp)
    }

    /// 把临时文件原子提交到目标（删旧目标 → 改名）。
    fn commit_temp(&self, temp: &std::path::Path, target: &str) -> Result<(), KernelError> {
        let target = fs_path(Path::new(target));
        #[cfg(windows)]
        if target.exists() {
            fs::remove_file(&target).map_err(|error| io_error(&error, &target))?;
        }
        fs::rename(temp, &target).map_err(|error| {
            let _ = fs::remove_file(temp);
            io_error(&error, &target)
        })?;
        // 改名成功后临时路径已不存在；失败时上面的闭包已清理。
        let _ = temp;
        Ok(())
    }
}

/// D3 的原子复制内核：先写到 `temp`，校验写入字节数，再改名到 `target`。
///
/// `copy` 是注入点：生产路径用 `fs::copy`，测试用可控的失败/短写闭包证明
/// “失败不落最终目标”不是碰巧。
fn copy_via_temp<F>(source: &Path, temp: &Path, target: &Path, copy: F) -> Result<u64, KernelError>
where
    F: FnOnce(&Path, &Path) -> io::Result<u64>,
{
    let source_fs = fs_path(source);
    let temp_fs = fs_path(temp);
    let target_fs = fs_path(target);
    let expected = fs::metadata(&source_fs)
        .map_err(|error| io_error(&error, source))?
        .len();
    let written = match copy(&source_fs, &temp_fs) {
        Ok(written) => written,
        Err(error) => {
            let _ = fs::remove_file(&temp_fs);
            return Err(io_error(&error, source));
        }
    };
    if written != expected {
        let _ = fs::remove_file(&temp_fs);
        return Err(KernelError::new(
            "E2008",
            "copy finished short; target left untouched",
            Some(format!(
                "{}: wrote {written} of {expected} bytes",
                source.display()
            )),
            false,
        ));
    }
    // `fs::rename` 在 Windows/Unix 上都可替换既有文件（已由测试覆盖），
    // 不先删目标，避免「改名失败 → 目标也没了」。
    if let Err(error) = fs::rename(&temp_fs, &target_fs) {
        let _ = fs::remove_file(&temp_fs);
        return Err(io_error(&error, target));
    }
    Ok(written)
}

/// 按固定块把源文件 `[start, end)` 复制到 `temp`（流式，内存恒定）。
fn copy_range_stream(source: &Path, start: u64, end: u64, temp: &Path) -> io::Result<()> {
    const COPY_CHUNK: usize = 64 * 1024;
    let mut input = fs::File::open(source)?;
    input.seek(SeekFrom::Start(start))?;
    let mut remaining = end - start;
    let mut output = fs::File::create(temp)?;
    let mut buffer = vec![0u8; COPY_CHUNK];
    while remaining > 0 {
        let want = (buffer.len() as u64).min(remaining) as usize;
        let read = input.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source shrank while copying split range",
            ));
        }
        output.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    output.flush()
}

/// 按顺序把多个源字节区间写入同一临时文件（F05：表头 + 记录）。
fn copy_ranges_stream(
    source: &Path,
    ranges: &[(u64, u64)],
    prefix: &[u8],
    temp: &Path,
) -> io::Result<()> {
    const COPY_CHUNK: usize = 64 * 1024;
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(temp)?;
    let mut buffer = vec![0u8; COPY_CHUNK];
    if !prefix.is_empty() {
        output.write_all(prefix)?;
    }
    for (start, end) in ranges {
        input.seek(SeekFrom::Start(*start))?;
        let mut remaining = end.saturating_sub(*start);
        while remaining > 0 {
            let want = (buffer.len() as u64).min(remaining) as usize;
            let read = input.read(&mut buffer[..want])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "source shrank while copying split ranges",
                ));
            }
            output.write_all(&buffer[..read])?;
            remaining -= read as u64;
        }
    }
    output.flush()
}

pub(crate) fn fs_path(path: impl AsRef<Path>) -> PathBuf {
    PathBuf::from(extended_path(&path.as_ref().to_string_lossy()))
}

fn path_exists(path: &Path) -> bool {
    fs_path(path).exists()
}

fn extended_path(path: &str) -> String {
    #[cfg(windows)]
    {
        if path.starts_with(r"\\?\") {
            return path.to_string();
        }
        // 以两种分隔符形式探测绝对路径：`\\UNC`/`//UNC` 与 `C:\`/`C:/`。
        // 相对路径与 `C:` 盘符相对形式不加前缀，保持 Win32 原语义。
        let slash_form = path.replace('\\', "/");
        let looks_absolute = slash_form.starts_with("//")
            || (slash_form.as_bytes().get(1) == Some(&b':')
                && slash_form.as_bytes().get(2) == Some(&b'/'));
        if looks_absolute {
            // 设计 04 §N4/§"Windows 长路径"：`\\?\` 前缀不吃 Win32 归一化，
            // 加前缀前先归一分隔符与 `.`/`..` 段（kernel 纯函数）；归一失败
            // （越界）时保留原串，让系统调用按既有错误路径报错。
            let normalized = kernel::path::try_normalize(path)
                .map(|value| value.replace('/', "\\"))
                .unwrap_or_else(|_| path.to_string());
            if let Some(rest) = normalized.strip_prefix(r"\\") {
                return format!(r"\\?\UNC\{rest}");
            }
            if normalized.as_bytes().get(1) == Some(&b':') {
                return format!(r"\\?\{normalized}");
            }
        }
        path.to_string()
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

pub(crate) fn strip_extended_path(path: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = path.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    path.to_string()
}

/// 规范化用户路径并返回剥离 `\\?\` 前缀的显示形式。
///
/// Windows 上 `std::fs::canonicalize` 恒返回带 `\\?\` 前缀的路径，直接透出会
/// 污染 Journal/UI；壳层一律经由本助手取 canonical 显示值（设计 04 §"Windows
/// 长路径"：前缀逻辑属适配层内部，业务层禁止自拼，不变量 8）。
pub fn canonicalize_display(path: &Path) -> Option<String> {
    fs::canonicalize(fs_path(path))
        .ok()
        .map(|canonical| strip_extended_path(&canonical.to_string_lossy()))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn entry_kind(metadata: &fs::Metadata) -> EntryKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        EntryKind::Symlink
    } else if file_type.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    }
}

fn attrs(metadata: &fs::Metadata, name: &str) -> EntryAttrs {
    EntryAttrs {
        readonly: metadata.permissions().readonly(),
        hidden: is_hidden(Path::new(name), metadata),
        placeholder: is_placeholder(metadata),
    }
}

pub(crate) fn is_hidden(path: &Path, metadata: &fs::Metadata) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with('.'))
        .unwrap_or(false)
    {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

#[cfg(windows)]
pub(crate) fn is_placeholder(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    metadata.file_attributes()
        & (FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
}

#[cfg(not(windows))]
pub(crate) fn is_placeholder(_metadata: &fs::Metadata) -> bool {
    false
}

/// 供 S01 预检使用的占位文件探测（只读元数据，不下载内容）。
pub fn is_placeholder_file(path: &Path) -> bool {
    fs::metadata(fs_path(path))
        .map(|metadata| is_placeholder(&metadata))
        .unwrap_or(false)
}

pub(crate) fn mtime(metadata: &fs::Metadata) -> String {
    metadata
        .modified()
        .map(format_rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn is_cross_device(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(18) | Some(17))
}

pub(crate) fn io_error(error: &io::Error, path: &Path) -> KernelError {
    let (code, retryable) = match error.kind() {
        io::ErrorKind::NotFound => ("E2001", false),
        io::ErrorKind::PermissionDenied => ("E2002", false),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => ("E2003", true),
        io::ErrorKind::TimedOut
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset => ("E2005", true),
        // D2：Windows 网络断线（R05 实测 os 64）的 kind 常落到 `Other`，不在这里
        // 显式认领就会被下面的默认分支判成 E2008（不可重试），D1 的重试与暂停
        // 也就永远不会触发。64/59/121/1236 分别是 NETNAME_DELETED / UNEXP_NET_ERR /
        // SEM_TIMEOUT / CONNECTION_ABORTED。
        _ if windows_network_error(error) => ("E2005", true),
        _ if matches!(error.raw_os_error(), Some(28) | Some(112)) => ("E2004", true),
        _ => ("E2008", false),
    };
    KernelError::new(
        code,
        error.to_string(),
        Some(path.to_string_lossy().into_owned()),
        retryable,
    )
}

#[cfg(windows)]
fn windows_network_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(64) | Some(59) | Some(121) | Some(1236)
    )
}

#[cfg(not(windows))]
fn windows_network_error(_error: &io::Error) -> bool {
    false
}

/// D1 补全：盘符映射的网络盘（`Z:\...`）用 Win32 判定（`GetDriveTypeW`）。
/// 纯字符串判定只能识别 UNC；映射盘在路径上看起来和本地盘一样，必须问系统。
#[cfg(windows)]
fn mapped_drive_is_remote(path: &str) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // Win32 `DRIVE_REMOTE` 的取值（windows-sys 0.61 把它放在需额外 feature 的
    // `Win32::System::WindowsProgramming` 模块，这里只用一个常量，不扩 feature）。
    const DRIVE_REMOTE: u32 = 4;

    let trimmed = path.trim_start();
    let bytes = trimmed.as_bytes();
    // 只认「盘符:」开头；UNC 已由字符串判定覆盖，相对路径没有盘符可问。
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut root: Vec<u16> = format!("{}:\\", (bytes[0] as char).to_ascii_uppercase())
        .encode_utf16()
        .collect();
    root.push(0);
    // SAFETY: `root` 是以 NUL 结尾的盘符根字符串；GetDriveTypeW 只读该缓冲区。
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    drive_type == DRIVE_REMOTE
}

#[cfg(not(windows))]
fn mapped_drive_is_remote(_path: &str) -> bool {
    false
}

/// 方案 §5.12 的介质判别：经 `IOCTL_STORAGE_QUERY_PROPERTY` 问
/// `StorageDeviceSeekPenaltyProperty`——`IncursSeekPenalty == false` 即 SSD/NVMe。
///
/// **必须开卷句柄**（`\.\X:`）而不是文件句柄：实测（2026-11-13 本机 NVMe）
/// 文件句柄一律 `ERROR_INVALID_PARAMETER(87)`，卷句柄才返回描述符。卷句柄
/// 不需要管理员权限，`dwDesiredAccess` 传 0 即可。
/// 任何一步失败都返回 `Unknown`（保守取低档），不影响任务正确性。
#[cfg(windows)]
fn volume_seek_penalty(path: &str) -> MediumKind {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
        IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    /// `DEV_PROP_V1`：seek-penalty 描述符的版本号。
    const DEV_PROP_V1: u32 = 1;

    // 卷句柄路径：只认「盘符:」开头；UNC 与映射网络盘已在上一层判为 Network，
    // 相对路径没有盘符可问。
    let bytes = path.trim_start().as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return MediumKind::Unknown;
    }
    let root = format!("{}{}", (bytes[0] as char).to_ascii_uppercase(), ":");
    let mut device: Vec<u16> = format!(r"\\.\{}", root).encode_utf16().collect();
    device.push(0);
    // SAFETY: `device` 以 NUL 结尾；CreateFileW 只读该缓冲区，随后关闭句柄。
    let handle = unsafe {
        CreateFileW(
            device.as_ptr(),
            0,
            FILE_SHARE_NONE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return MediumKind::Unknown;
    }
    let medium = {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            ..Default::default()
        };
        let mut descriptor = DEVICE_SEEK_PENALTY_DESCRIPTOR {
            Version: DEV_PROP_V1,
            Size: std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            IncursSeekPenalty: false,
        };
        let mut returned = 0u32;
        // SAFETY: `handle` 由上面的 CreateFileW 取得；输入/输出缓冲区长度与结构体
        // 大小一致；`returned` 是可写对齐的 u32。
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                std::ptr::addr_of!(query).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                std::ptr::addr_of_mut!(descriptor).cast(),
                std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
                std::ptr::addr_of_mut!(returned),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || returned < std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32 {
            MediumKind::Unknown
        } else if descriptor.IncursSeekPenalty {
            MediumKind::Hdd
        } else {
            MediumKind::SsdNvme
        }
    };
    // SAFETY: `handle` 由上面的 CreateFileW 取得，且没有泄漏。
    unsafe { CloseHandle(handle) };
    medium
}

#[cfg(not(windows))]
fn volume_seek_penalty(_path: &str) -> MediumKind {
    MediumKind::Unknown
}

/// 崩溃残留清理：隔离目录里的 `.batchdesk-copy-<pid>-<n>` 是 `copy_file_atomic`
/// 的中间态临时文件，正常复制成功后立即改名为最终隔离文件。进程崩溃会把它留下，
/// 而 Journal/保留期清理只认最终文件，故启动时按写入进程是否存活判定：
/// - 当前进程 PID 的文件跳过（本进程可能正在复制）；
/// - 其他 PID 仍存活则保留（可能是另一个实例的在途复制）；
/// - PID 已不存在的才删除（崩溃残留）。
///
/// 只扫描指定目录的非递归常规文件；删除失败不阻断启动。返回删除条数。
pub fn cleanup_abandoned_copy_temps(dir: &Path) -> usize {
    let Ok(reader) = fs::read_dir(dir) else {
        return 0;
    };
    let current = std::process::id();
    let mut removed = 0;
    for entry in reader.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(".batchdesk-copy-") else {
            continue;
        };
        let Some(pid) = rest
            .split('-')
            .next()
            .and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == current || pid_is_alive(pid) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(windows)]
fn pid_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: 只查询进程状态；成功取得的句柄在任何分支都立即关闭。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // 已退出但句柄仍被他人持有的进程对象照样能 OpenProcess（ADR-0084 §7 实机查实），
    // 故必须再读退出码：只有 STILL_ACTIVE 才算存活。
    let mut code = 0u32;
    unsafe {
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

/// `kill(pid, 0)` / Win32 探测的语义三态（2026-11-20）。
///
/// 抽成枚举是为了让**判定分支本身**可在任意平台被测试执行：syscall 是平台相关的，
/// 但「PermissionDenied 视为存活、NoSuchProcess 视为退出」这条规则与平台无关。
// 非 unix 构建里唯一的调用方（`pid_is_alive`）被 cfg 掉，但规则本身要有跨平台测试。
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeState {
    /// 存在且可发信号（`kill` 返回 0）。
    Deliverable,
    /// 存在但属他人（`kill` 返回 EPERM）——**仍是存活进程**。
    PermissionDenied,
    /// 不存在（`kill` 返回 ESRCH）。
    NoSuchProcess,
}

/// 由探测结果得出是否存活。Windows 侧语义等价：拿不到句柄＝已退出。
#[cfg_attr(not(unix), allow(dead_code))]
fn alive_from_probe(state: ProbeState) -> bool {
    match state {
        ProbeState::Deliverable | ProbeState::PermissionDenied => true,
        ProbeState::NoSuchProcess => false,
    }
}

/// 进程是否存活（Unix）。
///
/// 2026-11-20 修正：原实现只认 `/proc/<pid>`——**macOS 没有 `/proc`**，于是恒 false，
/// `cleanup_abandoned_copy_temps` 会把**其他存活实例**在途的 `.batchdesk-copy-*`
/// 当成崩溃残留删掉（跨实例丢数据）。改用 POSIX 标准的 `kill(pid, 0)`。
#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: `kill` 是 libc 的异步信号安全接口；sig=0 只做存在性与权限检查，不投递信号。
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let state = if result == 0 {
        ProbeState::Deliverable
    } else {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => ProbeState::PermissionDenied,
            _ => ProbeState::NoSuchProcess,
        }
    };
    alive_from_probe(state)
}

#[cfg(not(any(windows, unix)))]
fn pid_is_alive(_pid: u32) -> bool {
    false
}

pub fn now_rfc3339() -> String {
    format_rfc3339(SystemTime::now())
}

pub fn rfc3339_days_ago(days: u64) -> String {
    let seconds = days.saturating_mul(86_400);
    let cutoff = SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(seconds))
        .unwrap_or(UNIX_EPOCH);
    format_rfc3339(cutoff)
}

fn format_rfc3339(time: SystemTime) -> String {
    let seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    };
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    struct TempDir(PathBuf);

    #[test]
    fn rewrite_with_backup_commits_only_when_both_succeed() {
        let dir = TempDir::new();
        let quarantine = TempDir::new();
        let path = dir.0.join("src.txt");
        fs::write(&path, b"hello world\n").unwrap();
        let adapter = CliFsAdapter::new(Some(quarantine.0.clone()));

        let backup = adapter
            .rewrite_with_backup(path.to_str().unwrap(), &mut |reader, writer| {
                let mut data = Vec::new();
                reader
                    .read_to_end(&mut data)
                    .map_err(|error| KernelError::new("E1004", error.to_string(), None, false))?;
                writer
                    .write_all(&data)
                    .map_err(|error| KernelError::new("E3005", error.to_string(), None, false))?;
                writer
                    .write_all(
                        b"extra
",
                    )
                    .map_err(|error| KernelError::new("E3005", error.to_string(), None, false))?;
                Ok(())
            })
            .unwrap();

        // 提交生效：产物含新内容
        assert_eq!(fs::read(&path).unwrap(), b"hello world\nextra\n");
        // 备份存在且是原始内容（撤销可回滚）
        assert_eq!(fs::read(&backup).unwrap(), b"hello world\n");
        // 临时文件不残留
        let leftovers: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with(".batchdesk-rewrite-"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件应已提交/清理：{leftovers:?}");
    }

    #[test]
    fn rewrite_with_backup_leaves_source_untouched_when_rewrite_fails() {
        let dir = TempDir::new();
        let quarantine = TempDir::new();
        let path = dir.0.join("src.txt");
        let original = b"original content\n";
        fs::write(&path, original).unwrap();
        let adapter = CliFsAdapter::new(Some(quarantine.0.clone()));

        let error = adapter
            .rewrite_with_backup(path.to_str().unwrap(), &mut |_reader, _writer| {
                Err(KernelError::new("E3005", "boom", None, false))
            })
            .unwrap_err();
        assert_eq!(error.code, "E3005");

        // 源文件原样（不得提交半成品）
        assert_eq!(fs::read(&path).unwrap(), original);
        // 无临时文件残留
        let leftovers: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with(".batchdesk-rewrite-"))
            .collect();
        assert!(leftovers.is_empty(), "失败应清理临时文件：{leftovers:?}");
    }

    #[test]
    fn rewrite_with_backup_leaves_source_untouched_when_backup_fails() {
        let dir = TempDir::new();
        let path = dir.0.join("src.txt");
        let original = b"keep me\n";
        fs::write(&path, original).unwrap();
        // quarantine 指向一个**普通文件** → create_dir_all 失败 → 备份失败
        let blocker = dir.0.join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        let adapter = CliFsAdapter::new(Some(blocker));

        let error = adapter
            .rewrite_with_backup(path.to_str().unwrap(), &mut |reader, writer| {
                let mut data = Vec::new();
                reader
                    .read_to_end(&mut data)
                    .map_err(|error| KernelError::new("E1004", error.to_string(), None, false))?;
                writer
                    .write_all(&data)
                    .map_err(|error| KernelError::new("E3005", error.to_string(), None, false))?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.code, "E2008", "备份失败应如实上报：{}", error.code);

        // 源文件原样
        assert_eq!(fs::read(&path).unwrap(), original);
        // 改写线程可能已写出临时文件，但**不得提交**
        let leftovers: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with(".batchdesk-rewrite-"))
            .collect();
        assert!(leftovers.is_empty(), "未提交则不留临时文件：{leftovers:?}");
    }

    impl TempDir {
        fn new() -> Self {
            // 并行测试可能在同一时钟刻度取到相同纳秒；PID＋进程内序号保证唯一。
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "batchdesk-fs-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn read_stream_delivers_bounded_chunks_and_propagates_the_callback_error() {
        let dir = TempDir::new();
        let path = dir.0.join("big.bin");
        let data: Vec<u8> = (0..(STREAM_CHUNK_BYTES * 2 + 7))
            .map(|index| (index % 251) as u8)
            .collect();
        fs::write(&path, &data).unwrap();
        let adapter = CliFsAdapter::new(None);

        let mut chunks = Vec::new();
        adapter
            .read_stream(path.to_str().unwrap(), &mut |chunk| {
                chunks.push(chunk.len());
                Ok(())
            })
            .unwrap();
        assert_eq!(chunks.iter().sum::<usize>(), data.len(), "不得丢字节");
        assert!(
            chunks.iter().all(|size| *size <= STREAM_CHUNK_BYTES),
            "块大小必须受上限约束：{chunks:?}"
        );
        assert!(chunks.len() >= 3, "2 个整块＋余数应至少回调三次");

        // 回调报错必须中止读取并原样上抛（调用方据此判定条目失败）。
        let error = adapter
            .read_stream(path.to_str().unwrap(), &mut |_| {
                Err(KernelError::new("E3005", "stop", None, false))
            })
            .unwrap_err();
        assert_eq!(error.code, "E3005");
    }

    #[test]
    fn open_read_stream_pulls_bytes_on_demand_and_reports_missing_files() {
        let dir = TempDir::new();
        let path = dir.0.join("chunk.csv");
        let data = b"id,value\n1,10\n2,20\n";
        fs::write(&path, data).unwrap();
        let adapter = CliFsAdapter::new(None);

        let mut reader = adapter.open_read_stream(path.to_str().unwrap()).unwrap();
        let mut first = [0u8; 4];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"id,v");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, &data[4..], "拉取式读取不得丢字节");

        let error = match adapter.open_read_stream("/nope/missing.csv") {
            Ok(_) => panic!("missing files must fail instead of returning a reader"),
            Err(error) => error,
        };
        assert_eq!(error.code, "E2001");
    }

    #[test]
    fn rewrite_atomic_with_replaces_the_file_and_preserves_it_on_error() {
        let dir = TempDir::new();
        let path = dir.0.join("a.txt");
        fs::write(&path, b"a\r\nb\n").unwrap();
        let adapter = CliFsAdapter::new(None);

        adapter
            .rewrite_atomic_with(path.to_str().unwrap(), &mut |reader, writer| {
                let mut data = Vec::new();
                reader.read_to_end(&mut data).map_err(|error| {
                    KernelError::new("E5001", "read failed", Some(error.to_string()), false)
                })?;
                let upper: Vec<u8> = data.iter().map(|byte| byte.to_ascii_uppercase()).collect();
                writer.write_all(&upper).map_err(|error| {
                    KernelError::new("E3005", "write failed", Some(error.to_string()), false)
                })
            })
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"A\r\nB\n");

        let error = adapter
            .rewrite_atomic_with(path.to_str().unwrap(), &mut |_reader, _writer| {
                Err(KernelError::new("E3005", "boom", None, false))
            })
            .unwrap_err();
        assert_eq!(error.code, "E3005");
        assert_eq!(
            fs::read(&path).unwrap(),
            b"A\r\nB\n",
            "failed rewrite must keep the original file"
        );
    }

    fn write_error(error: &str) -> KernelError {
        KernelError::new(
            "E3005",
            "content rewrite failed",
            Some(error.to_string()),
            false,
        )
    }

    fn read_error(error: &str) -> KernelError {
        KernelError::new("E5001", "read failed", Some(error.to_string()), false)
    }

    /// 通道自己创建的临时文件必须在成功与失败两条路上都被清掉。
    fn leftover_temp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".batchdesk-"))
            .collect()
    }

    #[test]
    fn rewrite_atomic_with_buffers_many_small_writes() {
        // 重写器的真实形状：每行一次写、单行几个字节。这里既验内容逐字节正确（缓冲必须在
        // 改名前回灌完），也验失败路径：缓冲里还压着没落盘的字节时，半成品绝不能留在目标
        // 路径或临时路径上。
        let dir = TempDir::new();
        let path = dir.0.join("lines.txt");
        let source: Vec<u8> = (0..2_000)
            .flat_map(|index| format!("line-{index}\n").into_bytes())
            .collect();
        fs::write(&path, &source).unwrap();
        let adapter = CliFsAdapter::new(None);

        adapter
            .rewrite_atomic_with(path.to_str().unwrap(), &mut |reader, writer| {
                let mut buffer = [0u8; 1];
                loop {
                    let read = reader
                        .read(&mut buffer)
                        .map_err(|error| read_error(&error.to_string()))?;
                    if read == 0 {
                        break;
                    }
                    writer
                        .write_all(
                            &buffer[..read]
                                .iter()
                                .map(|byte| byte.to_ascii_uppercase())
                                .collect::<Vec<u8>>(),
                        )
                        .map_err(|error| write_error(&error.to_string()))?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            source.to_ascii_uppercase(),
            "逐字节写必须与整段写产物一致"
        );
        assert_eq!(
            leftover_temp_files(&dir.0),
            Vec::<String>::new(),
            "成功后不应留下临时文件"
        );

        fs::write(&path, &source).unwrap();
        let error = adapter
            .rewrite_atomic_with(path.to_str().unwrap(), &mut |reader, writer| {
                let mut buffer = [0u8; 64];
                for index in 0..200 {
                    let read = reader
                        .read(&mut buffer)
                        .map_err(|e| read_error(&e.to_string()))?;
                    writer
                        .write_all(&buffer[..read])
                        .map_err(|e| write_error(&e.to_string()))?;
                    if index == 7 {
                        return Err(KernelError::new("E3005", "中途失败", None, false));
                    }
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.code, "E3005");
        assert_eq!(
            fs::read(&path).unwrap(),
            source,
            "缓冲未落盘就失败时，原文件必须一个字节都没变"
        );
        assert_eq!(
            leftover_temp_files(&dir.0),
            Vec::<String>::new(),
            "失败路径必须删掉临时文件"
        );
    }

    #[test]
    fn write_atomic_with_buffers_many_small_writes() {
        // F10 清单写出器就是逐行写的；同一条缓冲纪律也要覆盖它。
        let dir = TempDir::new();
        let path = dir.0.join("listing.csv");
        fs::write(&path, b"stale").unwrap();
        let adapter = CliFsAdapter::new(None);

        adapter
            .write_atomic_with(path.to_str().unwrap(), &mut |writer| {
                for index in 0..3_000 {
                    let line = format!("row-{index},1\n");
                    writer
                        .write_all(line.as_bytes())
                        .map_err(|error| write_error(&error.to_string()))?;
                }
                Ok(())
            })
            .unwrap();
        let written = fs::read(&path).unwrap();
        assert!(written.starts_with(b"row-0,1\n"));
        assert!(written.ends_with(b"row-2999,1\n"));
        assert_eq!(written.iter().filter(|byte| **byte == b'\n').count(), 3_000);
        assert_eq!(leftover_temp_files(&dir.0), Vec::<String>::new());
    }

    #[test]
    fn quarantine_rename_restores_the_file() {
        let dir = TempDir::new();
        let source = dir.0.join("source.txt");
        let quarantine = dir.0.join("quarantine");
        fs::write(&source, b"content").unwrap();
        let adapter = CliFsAdapter::new(Some(quarantine.clone()));

        let quarantined = adapter
            .remove_to_quarantine(source.to_str().unwrap())
            .unwrap();
        assert!(!source.exists());
        assert!(Path::new(&quarantined).exists());

        let outcome = adapter
            .rename(&quarantined, source.to_str().unwrap(), ConflictPolicy::Skip)
            .unwrap();
        assert_eq!(outcome.outcome, PathOutcomeKind::Applied);
        assert!(source.exists());
        assert_eq!(fs::read(&source).unwrap(), b"content");
    }

    #[test]
    fn backup_copies_into_quarantine_and_keeps_the_original() {
        // 设计 01 §8：备份是复制而非移动；撤销用 dataRef 指向的备份还原。
        let dir = TempDir::new();
        let source = dir.0.join("source.txt");
        let quarantine = dir.0.join("quarantine");
        fs::write(&source, b"original").unwrap();
        let adapter = CliFsAdapter::new(Some(quarantine));

        let backup = adapter
            .backup_to_quarantine(source.to_str().unwrap())
            .unwrap();
        assert!(Path::new(&backup).exists());
        assert!(source.exists(), "backup must not move the original");
        assert_eq!(fs::read(&backup).unwrap(), b"original");

        let reserved = adapter.quarantine_target_path("out.csv").unwrap();
        assert!(
            !Path::new(&reserved).exists(),
            "reserved path must not exist yet"
        );
        // 路径分隔符随平台不同（Windows 为 `\`），断言必须走 Path 而非硬编码 `/`。
        let reserved_name = Path::new(&reserved)
            .file_name()
            .and_then(|value| value.to_str())
            .expect("reserved path should have a file name");
        assert!(
            reserved_name.ends_with(".csv") && reserved_name.starts_with("out."),
            "reserved name {reserved_name} should keep stem and extension"
        );
        let reserved_again = adapter.quarantine_target_path("out.csv").unwrap();
        assert_ne!(reserved, reserved_again, "reserved paths are unique");
    }

    #[test]
    fn failed_copy_preserves_an_existing_target() {
        // D3：copy 是「先删目标再复制」时，复制失败会把既有目标一起弄丢。
        // 用目录当源构造确定性失败（fs::copy 不接受目录），覆盖失败路径即可。
        let dir = TempDir::new();
        let source = dir.0.join("source-is-a-directory");
        let target = dir.0.join("target.txt");
        fs::create_dir(&source).unwrap();
        fs::write(&target, b"keep").unwrap();
        let adapter = CliFsAdapter::new(None);

        let error = adapter
            .copy(
                source.to_str().unwrap(),
                target.to_str().unwrap(),
                ConflictPolicy::Overwrite,
            )
            .unwrap_err();
        assert!(
            error.code.starts_with("E2"),
            "目录源应走文件系统错误码：{error:?}"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            b"keep",
            "复制失败不得破坏既有目标（D3）"
        );
        assert_eq!(
            leftover_temp_files(&dir.0),
            Vec::<String>::new(),
            "失败路径必须清掉临时文件"
        );
    }

    #[test]
    fn copy_replaces_existing_target_and_cleans_the_temp_file() {
        // D3 成功路径：临时文件完整写入后替换既有目标，且不留 `.batchdesk-copy-*`。
        let dir = TempDir::new();
        let source = dir.0.join("source.txt");
        let target = dir.0.join("target.txt");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        let adapter = CliFsAdapter::new(None);

        let outcome = adapter
            .copy(
                source.to_str().unwrap(),
                target.to_str().unwrap(),
                ConflictPolicy::Overwrite,
            )
            .unwrap();
        assert_eq!(outcome.outcome, PathOutcomeKind::Replaced);
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(leftover_temp_files(&dir.0), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn failed_copy_leaves_no_zero_byte_target() {
        // D3 的另一个形态：目标原本不存在时，std::fs::copy 在 Unix 上会先创建
        // 目标、再读源失败，留下 0 字节文件；恢复后重放又会被「目标已存在」跳过。
        let dir = TempDir::new();
        let source = dir.0.join("source-is-a-directory");
        let target = dir.0.join("fresh-target.txt");
        fs::create_dir(&source).unwrap();
        let adapter = CliFsAdapter::new(None);

        let error = adapter
            .copy(
                source.to_str().unwrap(),
                target.to_str().unwrap(),
                ConflictPolicy::Skip,
            )
            .unwrap_err();
        assert!(error.code.starts_with("E2"));
        assert!(
            !target.exists(),
            "复制失败不得在目标路径留下 0 字节半成品（D3）"
        );
        assert_eq!(leftover_temp_files(&dir.0), Vec::<String>::new());
    }

    #[test]
    fn short_or_failed_copy_never_reaches_the_target_path() {
        // 故障注入：底层 copy 只写了 3 字节却「成功」返回，或直接报错——两种都不许
        // 让半成品落到最终目标；这覆盖断线瞬间短写/0 字节的根因（D3）。
        let dir = TempDir::new();
        let source = dir.0.join("source.bin");
        let target = dir.0.join("target.bin");
        let temp = dir.0.join(".batchdesk-copy-test");
        fs::write(&source, b"abcdef").unwrap();
        fs::write(&target, b"keep").unwrap();

        let error = copy_via_temp(&source, &temp, &target, |_from, to| {
            fs::write(to, b"abc")?;
            Ok(3)
        })
        .unwrap_err();
        assert_eq!(error.code, "E2008", "短写必须报错，不得静默成功");
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert!(!temp.exists(), "短写失败必须清掉临时文件");

        let error = copy_via_temp(&source, &temp, &target, |_from, _to| {
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "network disconnected",
            ))
        })
        .unwrap_err();
        assert_eq!(error.code, "E2005", "断线错误要映射为网络不可达");
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert!(!temp.exists());
    }

    #[test]
    fn cleanup_removes_copy_temps_of_dead_pids_only() {
        // 实机 2026-11-08：S03 强杀落在跨卷复制中间态，隔离目录留下 `.batchdesk-copy-*`
        // 临时文件；Journal 与保留期清理都看不见它。启动清理只删写入 PID 已不存在的
        // 文件，保留本进程与其他存活实例的在途临时文件。
        let dir = TempDir::new();
        // 不能用 u32::MAX：POSIX `kill(pid as pid_t, 0)` 会把它转成 -1
        // （"所有进程"），在 Linux 上被判为存活 → CI 里 removed=0 而本地 Windows 绿。
        // 999999 是合法的 pid_t、且不可能是真实进程。
        let dead = dir.0.join(".batchdesk-copy-999999-1");
        fs::write(&dead, b"partial").unwrap();
        let live = dir
            .0
            .join(format!(".batchdesk-copy-{}-1", std::process::id()));
        fs::write(&live, b"in-flight").unwrap();
        let unrelated = dir.0.join("normal.txt");
        fs::write(&unrelated, b"keep").unwrap();

        let removed = cleanup_abandoned_copy_temps(&dir.0);
        assert_eq!(removed, 1);
        assert!(!dead.exists(), "死 PID 的临时文件必须清理");
        assert!(live.exists(), "当前进程的临时文件不得清理");
        assert!(unrelated.exists(), "非临时文件不得清理");
    }

    #[test]
    fn cleanup_of_missing_directory_is_a_noop() {
        let dir = TempDir::new();
        assert_eq!(cleanup_abandoned_copy_temps(&dir.0.join("missing")), 0);
    }

    #[cfg(unix)]
    #[test]
    fn live_child_process_is_alive_and_exited_one_is_not() {
        // 2026-11-20：原实现只认 `/proc/<pid>`，而 macOS 没有 /proc → 恒 false，
        // 于是**其他存活实例**在途的 `.batchdesk-copy-*` 会被当崩溃残留删掉（跨实例丢数据）。
        // 改用 POSIX `kill(pid, 0)`。这条用例在 Linux/macOS 都跑（`#[cfg(unix)]`）。
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        assert!(
            pid_is_alive(pid),
            "存活子进程必须判为存活（否则会误删在途复制）"
        );
        child.kill().expect("kill child");
        child.wait().expect("wait child");
        assert!(!pid_is_alive(pid), "已退出的进程不得判为存活");
    }

    #[test]
    fn probe_state_mapping_is_platform_independent() {
        // 判定分支与平台无关，故在**任何**开发机上都执行（含 Windows）：
        // EPERM 视为存活是本次修复的核心——把它当"已退出"就是跨实例误删。
        assert!(alive_from_probe(ProbeState::Deliverable));
        assert!(
            alive_from_probe(ProbeState::PermissionDenied),
            "存在但属他人的进程仍是存活进程"
        );
        assert!(!alive_from_probe(ProbeState::NoSuchProcess));
    }

    #[cfg(windows)]
    #[test]
    fn exited_child_process_is_not_alive_even_while_a_handle_remains_open() {
        // 实机 2026-11-09（ADR-0084 §7 走查）：强杀后的 PID 已退出，但进程对象仍可被
        // OpenProcess 打开（调用方还持有句柄时会一直如此），只看 OpenProcess 是否成功
        // 会把崩溃残留误判为"另一实例在途"而永不清理。必须再读退出码排除 STILL_ACTIVE。
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut child = std::process::Command::new(shell)
            .args(["/C", "exit 0"])
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        assert!(child.wait().expect("wait child").success());
        // 刻意保留 `child`（持有进程句柄）：这正是实机上 OpenProcess 仍成功的条件。
        assert!(!pid_is_alive(pid), "已退出进程不得判为存活");
        drop(child);
    }

    #[cfg(windows)]
    #[test]
    fn windows_network_disconnect_maps_to_e2005() {
        // D2：R05 断线实测 os error 64 落 E2008；Windows 网络错误必须统一映射为
        // E2005（retryable），否则 D1 的重试/暂停判据永远等不到。
        for raw in [64, 59, 121, 1236] {
            let error = io_error(
                &io::Error::from_raw_os_error(raw),
                Path::new(r"\\server\share\f.txt"),
            );
            assert_eq!(error.code, "E2005", "raw os error {raw}");
            assert!(error.retryable, "raw os error {raw} 必须可重试");
        }
    }

    #[test]
    fn network_path_detection_keeps_unc_and_rejects_local_drive() {
        let adapter = CliFsAdapter::new(None);
        assert!(
            adapter.is_network_path(r"\\server\share\file.txt"),
            "UNC 必须判为网络路径"
        );
        assert!(
            adapter.is_network_path(r"\\localhost\batchdesk-pause\data\p0000-b.bin"),
            "本机 localhost UNC 必须判为网络路径（断线暂停实机回归）"
        );
        assert!(
            adapter.is_network_path("//server/share/file.txt"),
            "正斜杠 UNC 必须判为网络路径"
        );
        let local = std::env::current_exe().expect("current exe");
        assert!(
            !adapter.is_network_path(&local.to_string_lossy()),
            "本机可执行文件所在盘不能被误判为网络盘"
        );
        assert!(
            !adapter.is_network_path("relative\\path.txt"),
            "没有盘符的相对路径不能判为网络盘"
        );
    }

    #[test]
    fn rename_sequence_avoids_existing_target() {
        let dir = TempDir::new();
        let source = dir.0.join("source.txt");
        let target = dir.0.join("target.txt");
        fs::write(&source, b"source").unwrap();
        fs::write(&target, b"target").unwrap();
        let adapter = CliFsAdapter::new(None);

        let outcome = adapter
            .rename(
                source.to_str().unwrap(),
                target.to_str().unwrap(),
                ConflictPolicy::Sequence,
            )
            .unwrap();
        assert_eq!(outcome.outcome, PathOutcomeKind::Applied);
        assert_ne!(outcome.final_path, target.to_string_lossy());
        assert!(Path::new(&outcome.final_path).exists());
        assert_eq!(fs::read(&target).unwrap(), b"target");
    }

    #[test]
    fn rfc3339_formats_a_known_timestamp() {
        let time = UNIX_EPOCH + std::time::Duration::from_secs(0);
        assert_eq!(format_rfc3339(time), "1970-01-01T00:00:00Z");
        let time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        assert_eq!(format_rfc3339(time), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn content_hash_matches_blake3_and_rejects_unknown_algorithm() {
        let dir = TempDir::new();
        let path = dir.0.join("hash.txt");
        fs::write(&path, b"abc").unwrap();
        let adapter = CliFsAdapter::new(None);
        let actual = adapter
            .content_hash(path.to_str().unwrap(), "blake3")
            .unwrap();
        assert_eq!(
            actual.as_deref(),
            Some(blake3::hash(b"abc").to_hex().as_str())
        );
        assert_eq!(
            adapter
                .content_hash(path.to_str().unwrap(), "sha256")
                .unwrap(),
            None
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn extended_path_is_identity_on_unix() {
        assert_eq!(extended_path("/tmp/a.txt"), "/tmp/a.txt");
        assert_eq!(strip_extended_path("/tmp/a.txt"), "/tmp/a.txt");
    }

    #[cfg(windows)]
    #[test]
    fn extended_path_prefixes_drive_and_unc_paths() {
        assert_eq!(extended_path(r"C:\tmp\a.txt"), r"\\?\C:\tmp\a.txt");
        assert_eq!(
            extended_path(r"\\server\share\a.txt"),
            r"\\?\UNC\server\share\a.txt"
        );
        assert_eq!(strip_extended_path(r"\\?\C:\tmp\a.txt"), r"C:\tmp\a.txt");
        assert_eq!(
            strip_extended_path(r"\\?\UNC\server\share\a.txt"),
            r"\\server\share\a.txt"
        );
    }

    #[test]
    fn copy_range_atomic_writes_only_the_requested_slice() {
        let dir = TempDir::new();
        let source = dir.0.join("source.txt");
        let target = dir.0.join("part.txt");
        fs::write(&source, b"aaa\nbbb\nccc\n").unwrap();
        let adapter = CliFsAdapter::new(Some(dir.0.join("quarantine")));

        let outcome = adapter
            .copy_range_atomic(
                &source.to_string_lossy(),
                0,
                8,
                &target.to_string_lossy(),
                ConflictPolicy::Skip,
            )
            .unwrap();
        assert_eq!(outcome.outcome, PathOutcomeKind::Applied);
        assert_eq!(fs::read(&target).unwrap(), b"aaa\nbbb\n");
        assert_eq!(
            fs::read(&source).unwrap(),
            b"aaa\nbbb\nccc\n",
            "range copy keeps the source"
        );
    }

    /// 方案 §5.1：UTF-16 分片每片都要 BOM——执行层在全部区间之前**只写一次**前缀，
    /// 且不能因为补写而改动区间内容（K08 / ADR-0070）。
    #[test]
    fn copy_ranges_atomic_writes_the_prefix_once_before_all_ranges() {
        let dir = TempDir::new();
        let source = dir.0.join("utf16.csv");
        let target = dir.0.join("part.csv");
        fs::write(&source, [0xFF, 0xFE, b'h', 0, b'\n', 0, b'1', 0, b'\n', 0]).unwrap();
        let adapter = CliFsAdapter::new(Some(dir.0.join("quarantine")));

        let outcome = adapter
            .copy_ranges_atomic(
                &source.to_string_lossy(),
                &[(6, 10)],
                &[0xFF, 0xFE],
                &target.to_string_lossy(),
                ConflictPolicy::Skip,
            )
            .unwrap();
        assert_eq!(outcome.outcome, PathOutcomeKind::Applied);
        assert_eq!(
            fs::read(&target).unwrap(),
            vec![0xFF, 0xFE, b'1', 0, b'\n', 0],
            "前缀只写一次，区间内容原样带出"
        );
    }

    #[test]
    fn read_ranges_returns_selected_bytes_and_rejects_invalid_spans() {
        let dir = TempDir::new();
        let source = dir.0.join("source.csv");
        fs::write(&source, b"header\nrow1\nrow2\n").unwrap();
        let adapter = CliFsAdapter::new(Some(dir.0.join("quarantine")));
        let source_text = source.to_string_lossy();

        assert_eq!(
            adapter
                .read_ranges(source_text.as_ref(), &[(0, 7), (7, 12)])
                .unwrap(),
            b"header\nrow1\n"
        );
        assert_eq!(
            adapter
                .read_ranges(source_text.as_ref(), &[(0, 999)])
                .unwrap_err()
                .code,
            "E2010"
        );
        assert_eq!(
            adapter
                .read_ranges(source_text.as_ref(), &[(3, 3)])
                .unwrap_err()
                .code,
            "E1002"
        );
    }

    /// 流式区间读（ADR-0099）：字节内容与 `read_ranges` 完全一致，但边读边回调，
    /// 内存 O(块)；回调错误必须向上传播（不得吞掉后继续读）。
    #[test]
    fn read_ranges_stream_delivers_the_same_bytes_in_order_and_propagates_callback_error() {
        let dir = TempDir::new();
        let source = dir.0.join("source.csv");
        fs::write(
            &source,
            b"header
row1
row2
",
        )
        .unwrap();
        let adapter = CliFsAdapter::new(Some(dir.0.join("quarantine")));
        let source_text = source.to_string_lossy();

        let mut joined = Vec::new();
        adapter
            .read_ranges_stream(source_text.as_ref(), &[(0, 7), (7, 12)], &mut |chunk| {
                joined.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            joined,
            b"header
row1
"
        );

        // 边界校验与 read_ranges 同口径
        assert_eq!(
            adapter
                .read_ranges_stream(source_text.as_ref(), &[(0, 999)], &mut |_| Ok(()))
                .unwrap_err()
                .code,
            "E2010"
        );
        assert_eq!(
            adapter
                .read_ranges_stream(source_text.as_ref(), &[(3, 3)], &mut |_| Ok(()))
                .unwrap_err()
                .code,
            "E1002"
        );

        // 回调错误向上传播，且不再继续读。
        // 用大于单个读取块（64 KiB）的区间，确保会走到第二块。
        let big = dir.0.join("big.bin");
        fs::write(&big, vec![b'x'; 200_000]).unwrap();
        let big_text = big.to_string_lossy();
        let mut calls = 0u32;
        let error = adapter
            .read_ranges_stream(big_text.as_ref(), &[(0, 200_000)], &mut |chunk| {
                calls += 1;
                let _ = chunk;
                if calls == 1 {
                    Ok(())
                } else {
                    Err(KernelError::new("E5001", "injected", None, true))
                }
            })
            .unwrap_err();
        assert_eq!(error.code, "E5001");
        assert_eq!(calls, 2, "第二块触发注入错误后应中止");
    }

    #[cfg(windows)]
    #[test]
    fn extended_path_normalizes_before_prefixing_and_keeps_relative_paths() {
        // `\\?\` 前缀不吃 Win32 归一化：加前缀前先统一分隔符并消解 `.`/`..`。
        assert_eq!(extended_path("C:/tmp/a.txt"), r"\\?\C:\tmp\a.txt");
        assert_eq!(extended_path(r"C:\tmp\.\sub\..\a.txt"), r"\\?\C:\tmp\a.txt");
        assert_eq!(
            extended_path("//server/share/a.txt"),
            r"\\?\UNC\server\share\a.txt"
        );
        assert_eq!(extended_path("relative/a.txt"), "relative/a.txt");
        assert_eq!(
            extended_path("C:data"),
            "C:data",
            "drive-relative stays unprefixed"
        );
    }

    /// 平台能力探测：适配层是唯一允许知道"平台是什么"的地方，内核只收到值。
    #[test]
    fn name_rules_follow_the_host_platform() {
        let rules = name_rules();
        let expect_windows = cfg!(windows);
        assert_eq!(
            rules == kernel::conflict::NameRules::windows(),
            expect_windows
        );
        assert_eq!(
            rules == kernel::conflict::NameRules::posix(),
            !expect_windows
        );
        // 行为面：`CON.txt` 在 Windows 上是保留名，在 POSIX 上是普通文件名。
        let warnings = kernel::conflict::validate_target_name("CON.txt", rules);
        assert_eq!(warnings.is_empty(), !expect_windows, "{warnings:?}");
        // 端口与自由函数必须同源，否则壳层两条采集路径会分叉。
        assert_eq!(CliFsAdapter::new(None).name_rules(), rules);
    }

    /// 大小写能力：Windows/macOS 默认卷不区分大小写，Linux 区分。
    ///
    /// 这条用例在同一份代码里对三个平台各自成立——macOS 分支目前没有 CI job 跑，
    /// 属 ADR-0073 §5 记的残余（人工在 mac 上跑一次即可，先由代码与设计表一致）。
    #[test]
    fn case_sensitivity_follows_the_host_platform() {
        let expected = if cfg!(windows) || cfg!(target_os = "macos") {
            CaseSense::CaseInsensitive
        } else {
            CaseSense::Sensitive
        };
        assert_eq!(case_sensitivity(), expected);
        assert_eq!(CliFsAdapter::new(None).case_sensitivity(), expected);
    }
}

/// 方案 §5.12 的介质判别实机用例（仅 Windows）。
///
/// 断言只取**确定性**的三条：本地卷不得判成网络盘、UNC 必须判成网络盘、
/// 无盘符路径问不出介质。至于是 SSD 还是机械盘取决于具体存储栈（本机 NVMe），
/// 不写死——判别失败时实现会保守返回 `Unknown` 并落到低档，那是设计好的降级。
#[cfg(all(test, windows))]
mod medium_tests {
    use kernel::fs::{FsAdapter, MediumKind};

    #[test]
    fn local_volume_is_not_network() {
        let dir = std::env::temp_dir();
        let path = dir.join("batchdesk-medium-probe.txt");
        std::fs::write(&path, b"x").unwrap();
        let medium = super::CliFsAdapter::new(None).medium_kind(&path.to_string_lossy());
        eprintln!("local volume reported as {medium:?}");
        assert_ne!(medium, MediumKind::Network, "本地卷不该判成网络盘");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unc_is_network_and_relative_path_is_unknown() {
        let fs = super::CliFsAdapter::new(None);
        assert_eq!(
            fs.medium_kind(r"\\server\\share\a.txt"),
            MediumKind::Network,
            "UNC 必须在问 IOCTL 之前就判成网络盘"
        );
        assert_eq!(
            fs.medium_kind(r"relative\path.txt"),
            MediumKind::Unknown,
            "没有盘符就没有卷句柄可开，应如实返回 Unknown"
        );
    }
}
