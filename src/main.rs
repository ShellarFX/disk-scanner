#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod scanner;

use iced::futures::channel::mpsc;
use iced::widget::{
    button, column, container, progress_bar, row, rule, scrollable, text, Space,
};
use iced::{color, Element, Length, Task, Theme};
use scanner::{DirEntry, ScanPhase, ScanProgress, scan_with_progress};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn main() -> iced::Result {
    iced::application(DiskScanner::boot, DiskScanner::update, DiskScanner::view)
        .title("Disk Scanner")
        .theme(DiskScanner::theme)
        .window_size((1000.0, 700.0))
        .run()
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Message {
    SelectFolder,
    FolderSelected(Option<PathBuf>),
    ScanProgress(ScanProgress),
    CancelScan,
    NavigateInto(PathBuf),
    NavigateUp,
    RevealInExplorer(PathBuf),
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DiskScanner {
    root: Option<Arc<DirEntry>>,
    current_path: Option<PathBuf>,
    scanning: bool,
    history: Vec<PathBuf>,
    progress: Option<ScanProgress>,
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl DiskScanner {
    fn boot() -> (Self, Task<Message>) {
        (Self::default(), Task::none())
    }

    fn theme(&self) -> Theme {
        Theme::Dark
    }

    // ---------------------------------------------------------------------------
    // Update
    // ---------------------------------------------------------------------------

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SelectFolder => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Select folder to scan")
                            .pick_folder()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    Message::FolderSelected,
                );
            }
            Message::FolderSelected(Some(path)) => {
                self.scanning = true;
                self.root = None;
                self.history.clear();
                self.current_path = Some(path.clone());
                self.progress = None;

                let cancel_flag = Arc::new(AtomicBool::new(false));
                self.cancel_flag = Some(cancel_flag.clone());

                let (sender, receiver) = mpsc::channel(64);
                std::thread::spawn(move || {
                    scan_with_progress(path, cancel_flag, sender);
                });
                return Task::stream(receiver).map(Message::ScanProgress);
            }
            Message::FolderSelected(None) => {}
            Message::ScanProgress(progress) => {
                match &progress.phase {
                    ScanPhase::Complete(entry) => {
                        self.scanning = false;
                        self.root = Some(entry.clone());
                        self.cancel_flag = None;
                    }
                    ScanPhase::Cancelled => {
                        self.scanning = false;
                        self.cancel_flag = None;
                    }
                    ScanPhase::Counting | ScanPhase::Building => {}
                }
                self.progress = Some(progress);
            }
            Message::CancelScan => {
                if let Some(flag) = &self.cancel_flag {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            Message::NavigateInto(path) => {
                self.navigate_to(path);
            }
            Message::NavigateUp => {
                if let Some(prev) = self.history.pop() {
                    self.current_path = Some(prev);
                }
            }
            Message::RevealInExplorer(path) => {
                reveal_path(&path);
            }
        }
        Task::none()
    }

    /// Navigate to `target`, rebuilding history as the path from root to target's parent.
    fn navigate_to(&mut self, target: PathBuf) {
        if let Some(root) = &self.root {
            let root_path = &root.path;
            self.history.clear();
            // Build history: each ancestor between root (inclusive) and target (exclusive)
            if let Ok(suffix) = target.strip_prefix(root_path) {
                let mut accumulated = root_path.clone();
                for component in suffix.components() {
                    self.history.push(accumulated.clone());
                    accumulated = accumulated.join(component);
                }
                // The last accumulated == target, which becomes current_path (not in history)
            }
            self.current_path = Some(target);
        } else {
            self.current_path = Some(target);
        }
    }

    fn find_entry<'a>(root: &'a DirEntry, target: &PathBuf) -> Option<&'a DirEntry> {
        if &root.path == target {
            return Some(root);
        }
        for child in &root.children {
            if let Some(found) = Self::find_entry(child, target) {
                return Some(found);
            }
        }
        None
    }

    // ---------------------------------------------------------------------------
    // View — top level
    // ---------------------------------------------------------------------------

    fn view(&self) -> Element<'_, Message> {
        let content: Element<Message> = if self.scanning {
            self.view_scanning()
        } else if let (Some(root), Some(current_path)) = (&self.root, &self.current_path) {
            if let Some(entry) = Self::find_entry(root, current_path) {
                self.view_results(entry, root)
            } else {
                text("Directory not found").into()
            }
        } else if let Some(progress) = &self.progress {
            if progress.phase == ScanPhase::Cancelled {
                self.view_cancelled(progress)
            } else {
                self.view_welcome()
            }
        } else {
            self.view_welcome()
        };

        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    // ---------------------------------------------------------------------------
    // Welcome screen
    // ---------------------------------------------------------------------------

    fn view_welcome(&self) -> Element<'_, Message> {
        let logo = text("Disk Scanner").size(32);
        let subtitle = text("Analyze disk space usage").size(14).color(color!(0x888888));

        let scan_btn = button(
            row![text("Scan Folder").size(16)]
                .padding([4, 12])
                .align_y(iced::Alignment::Center),
        )
        .on_press(Message::SelectFolder)
        .padding([10, 24]);

        container(
            column![logo, subtitle, Space::new().height(20), scan_btn,]
                .spacing(8)
                .align_x(iced::Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
    }

    // ---------------------------------------------------------------------------
    // Cancelled screen
    // ---------------------------------------------------------------------------

    fn view_cancelled(&self, progress: &ScanProgress) -> Element<'_, Message> {
        let info = format!(
            "Scanned {} files, {} dirs ({}) before cancellation",
            format_count(progress.files_found),
            format_count(progress.dirs_found),
            format_size(progress.bytes_found),
        );

        container(
            column![
                text("Scan cancelled").size(20),
                text(info).size(14).color(color!(0x888888)),
                Space::new().height(16),
                button("New Scan")
                    .on_press(Message::SelectFolder)
                    .padding([8, 20]),
            ]
            .spacing(8)
            .align_x(iced::Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
    }

    // ---------------------------------------------------------------------------
    // Scanning screen
    // ---------------------------------------------------------------------------

    fn view_scanning(&self) -> Element<'_, Message> {
        let Some(progress) = &self.progress else {
            return container(
                column![text("Starting scan...").size(16), progress_bar(0.0..=1.0, 0.0),]
                    .spacing(12)
                    .width(400),
            )
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        };

        let elapsed = progress.elapsed;
        let rate = if elapsed.as_secs_f64() > 0.0 {
            (progress.files_found + progress.dirs_found) as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };

        let phase_label = match &progress.phase {
            ScanPhase::Counting => "Scanning (parallel)...",
            ScanPhase::Building => "Building tree...",
            _ => "Scanning...",
        };

        let (fraction, pct_text) = if progress.disk_used_bytes > 0
            && matches!(progress.phase, ScanPhase::Counting)
        {
            let frac = (progress.bytes_found as f64 / progress.disk_used_bytes as f64).min(1.0);
            (frac as f32, format!("{:.1}%", frac * 100.0))
        } else if matches!(progress.phase, ScanPhase::Building) {
            (1.0, "100%".to_string())
        } else {
            (0.0, "0.0%".to_string())
        };

        let progress_section = column![
            text(phase_label).size(18),
            row![
                text(pct_text.clone()).size(13).width(50),
                progress_bar(0.0..=1.0, fraction),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
        ]
        .spacing(8);

        let stats = row![
            mini_stat("Files", &format_count(progress.files_found)),
            mini_stat("Dirs", &format_count(progress.dirs_found)),
            mini_stat("Size", &format_size(progress.bytes_found)),
            mini_stat("Rate", &format!("{:.0}/s", rate)),
            mini_stat("Time", &format_duration(elapsed)),
            mini_stat("Errors", &format_count(progress.errors)),
        ]
        .spacing(4);

        let disk_stats = row![
            mini_stat("Disk", &format_size(progress.disk_total_bytes)),
            mini_stat("Used", &format_size(progress.disk_used_bytes)),
            mini_stat("Free", &format_size(progress.disk_free_bytes)),
        ]
        .spacing(4);

        let current = truncate_path(&progress.current_path, 90);

        let cancel_btn = button(text("Cancel").size(13))
            .on_press(Message::CancelScan)
            .padding([6, 16])
            .style(button::danger);

        container(
            column![
                progress_section,
                Space::new().height(8),
                stats,
                disk_stats,
                rule::horizontal(1),
                text(current).size(11).color(color!(0x666666)),
                Space::new().height(4),
                cancel_btn,
            ]
            .spacing(6)
            .width(600)
            .align_x(iced::Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(20)
        .into()
    }

    // ---------------------------------------------------------------------------
    // Results screen — main browser
    // ---------------------------------------------------------------------------

    fn view_results<'a>(&'a self, entry: &'a DirEntry, root: &'a DirEntry) -> Element<'a, Message> {
        // -- Top bar: new scan + breadcrumbs
        let top_bar = self.view_top_bar(entry);

        // -- Info strip
        let info_strip = self.view_info_strip(entry, root);

        // -- Column header
        let col_header = container(
            row![
                text("Name").size(11).width(Length::FillPortion(5)),
                text("Size").size(11).width(Length::FillPortion(2)),
                text("% of parent").size(11).width(Length::FillPortion(2)),
                text("").size(11).width(Length::FillPortion(3)),
            ]
            .spacing(8)
            .padding([0, 12]),
        )
        .style(|_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(color!(0x1a1a2e))),
            ..Default::default()
        })
        .padding([6, 0]);

        // -- File list
        let file_list = self.view_file_list(entry);

        // -- Bottom status bar
        let status_bar = self.view_status_bar(entry);

        column![top_bar, info_strip, col_header, file_list, status_bar,]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_top_bar<'a>(&'a self, entry: &'a DirEntry) -> Element<'a, Message> {
        let new_scan_btn = button(text("Scan").size(12))
            .on_press(Message::SelectFolder)
            .padding([5, 14]);

        let up_btn = if !self.history.is_empty() {
            button(text("Up").size(12))
                .on_press(Message::NavigateUp)
                .padding([5, 14])
        } else {
            button(text("Up").size(12)).padding([5, 14])
        };

        let reveal_btn = button(text("Reveal").size(12))
            .on_press(Message::RevealInExplorer(entry.path.clone()))
            .padding([5, 14]);

        // Breadcrumb trail
        let breadcrumbs = self.view_breadcrumbs(entry);

        container(
            row![new_scan_btn, up_btn, reveal_btn, breadcrumbs,]
                .spacing(8)
                .align_y(iced::Alignment::Center),
        )
        .padding([8, 12])
        .width(Length::Fill)
        .style(|_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(color!(0x111122))),
            ..Default::default()
        })
        .into()
    }

    fn view_breadcrumbs<'a>(&'a self, _entry: &'a DirEntry) -> Element<'a, Message> {
        let mut parts: Vec<Element<Message>> = Vec::new();

        let (Some(root), Some(current)) = (&self.root, &self.current_path) else {
            return row![].into();
        };

        // Build breadcrumb segments from the path hierarchy between root and current.
        // e.g. root=/Users, current=/Users/admin/Documents =>
        //   segments: [("/Users", "Users"), ("/Users/admin", "admin"), ("/Users/admin/Documents", "Documents")]
        let root_path = &root.path;
        let suffix = current.strip_prefix(root_path).unwrap_or(Path::new(""));
        let mut accumulated = root_path.clone();

        // Collect all segments: (full_path, display_name)
        let mut segments: Vec<(PathBuf, String)> = Vec::new();

        // Root segment
        let root_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root_path.display().to_string());
        segments.push((root_path.clone(), root_name));

        // Intermediate + current segments
        for component in suffix.components() {
            accumulated = accumulated.join(component);
            let name = component.as_os_str().to_string_lossy().to_string();
            segments.push((accumulated.clone(), name));
        }

        let last_idx = segments.len().saturating_sub(1);

        for (i, (seg_path, seg_name)) in segments.iter().enumerate() {
            if i > 0 {
                parts.push(
                    text("/")
                        .size(12)
                        .color(color!(0x555555))
                        .into(),
                );
            }

            if i == last_idx {
                // Current level — non-clickable, highlighted
                parts.push(
                    text(seg_name.clone())
                        .size(12)
                        .color(color!(0x88aaff))
                        .into(),
                );
            } else {
                // Ancestor — clickable
                parts.push(
                    button(text(seg_name.clone()).size(12))
                        .on_press(Message::NavigateInto(seg_path.clone()))
                        .padding([2, 6])
                        .style(button::text)
                        .into(),
                );
            }
        }

        scrollable(row(parts).spacing(2).align_y(iced::Alignment::Center))
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default(),
            ))
            .width(Length::Fill)
            .into()
    }

    fn view_info_strip<'a>(&'a self, entry: &'a DirEntry, root: &'a DirEntry) -> Element<'a, Message> {
        let pct_of_root = if root.size > 0 {
            format!("{:.1}%", entry.size as f64 / root.size as f64 * 100.0)
        } else {
            "-".to_string()
        };

        let pct_of_disk = self
            .progress
            .as_ref()
            .map(|p| {
                if p.disk_used_bytes > 0 {
                    format!(
                        "{:.1}%",
                        entry.size as f64 / p.disk_used_bytes as f64 * 100.0
                    )
                } else {
                    "-".to_string()
                }
            })
            .unwrap_or("-".to_string());

        let disk_info = self
            .progress
            .as_ref()
            .map(|p| {
                format!(
                    "Disk: {} total, {} free",
                    format_size(p.disk_total_bytes),
                    format_size(p.disk_free_bytes),
                )
            })
            .unwrap_or_default();

        let scan_time = self
            .progress
            .as_ref()
            .map(|p| format!("Scanned in {}", format_duration(p.elapsed)))
            .unwrap_or_default();

        let left = row![
            info_chip("Size", &format_size(entry.size)),
            info_chip("Files", &format_count(entry.file_count)),
            info_chip("Dirs", &format_count(entry.dir_count)),
            info_chip("% Root", &pct_of_root),
            info_chip("% Disk", &pct_of_disk),
        ]
        .spacing(4)
        .align_y(iced::Alignment::Center);

        let right = row![
            text(disk_info).size(11).color(color!(0x666666)),
            text(scan_time).size(11).color(color!(0x666666)),
        ]
        .spacing(16)
        .align_y(iced::Alignment::Center);

        container(
            row![left, Space::new().width(Length::Fill), right]
                .align_y(iced::Alignment::Center)
                .spacing(8),
        )
        .padding([6, 12])
        .width(Length::Fill)
        .style(|_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(color!(0x0d0d1a))),
            ..Default::default()
        })
        .into()
    }

    fn view_file_list<'a>(&'a self, entry: &'a DirEntry) -> Element<'a, Message> {
        if entry.children.is_empty() {
            return container(
                text("Empty directory")
                    .size(14)
                    .color(color!(0x666666)),
            )
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        }

        let rows: Vec<Element<Message>> = entry
            .children
            .iter()
            .take(500)
            .map(|child| self.view_file_row(child, entry.size))
            .collect();

        scrollable(column(rows))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_file_row<'a>(&'a self, child: &'a DirEntry, parent_size: u64) -> Element<'a, Message> {
        let fraction = if parent_size > 0 {
            child.size as f32 / parent_size as f32
        } else {
            0.0
        };
        let pct = fraction * 100.0;

        let type_indicator = if child.is_dir {
            text("D").size(10).color(color!(0x5588cc))
        } else {
            text("F").size(10).color(color!(0x666666))
        };

        let name_text = text(&child.name).size(13);

        let name_col = row![type_indicator, name_text]
            .spacing(6)
            .align_y(iced::Alignment::Center)
            .width(Length::FillPortion(5));

        let size_text = if child.is_dir {
            text(format!(
                "{}  ({} items)",
                format_size(child.size),
                format_count(child.file_count + child.dir_count),
            ))
            .size(12)
        } else {
            text(format_size(child.size)).size(12)
        };

        let size_col = container(size_text).width(Length::FillPortion(2));

        let pct_text = text(format!("{pct:.1}%")).size(12).color(if pct > 50.0 {
            color!(0xff6666)
        } else if pct > 20.0 {
            color!(0xffaa44)
        } else if pct > 5.0 {
            color!(0xcccccc)
        } else {
            color!(0x777777)
        });

        let pct_col = container(pct_text).width(Length::FillPortion(2));

        let bar = progress_bar(0.0..=1.0, fraction)
            .length(Length::FillPortion(3))
            .girth(14);

        let reveal_btn = button(text("Reveal").size(10))
            .on_press(Message::RevealInExplorer(child.path.clone()))
            .padding([2, 8]);

        let content = row![name_col, size_col, pct_col, bar, reveal_btn]
            .spacing(8)
            .padding([5, 12])
            .align_y(iced::Alignment::Center);

        if child.is_dir {
            button(content)
                .on_press(Message::NavigateInto(child.path.clone()))
                .width(Length::Fill)
                .padding(0)
                .style(button::text)
                .into()
        } else {
            container(content).width(Length::Fill).into()
        }
    }

    fn view_status_bar<'a>(&'a self, entry: &'a DirEntry) -> Element<'a, Message> {
        let errors = if entry.error_count > 0 {
            format!("{} errors", entry.error_count)
        } else {
            String::new()
        };

        let item_count = format!(
            "{} items ({} shown)",
            entry.children.len(),
            entry.children.len().min(500)
        );

        container(
            row![
                text(item_count.clone()).size(11).color(color!(0x666666)),
                Space::new().width(Length::Fill),
                text(errors).size(11).color(color!(0xcc4444)),
            ]
            .align_y(iced::Alignment::Center),
        )
        .padding([4, 12])
        .width(Length::Fill)
        .style(|_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(color!(0x111122))),
            ..Default::default()
        })
        .into()
    }
}

// ---------------------------------------------------------------------------
// Reusable components
// ---------------------------------------------------------------------------

fn mini_stat<'a>(label: &str, value: &str) -> Element<'a, Message> {
    container(
        column![
            text(label.to_string()).size(10).color(color!(0x666666)),
            text(value.to_string()).size(14),
        ]
        .spacing(1),
    )
    .padding([4, 10])
    .width(Length::Fill)
    .into()
}

fn info_chip<'a>(label: &str, value: &str) -> Element<'a, Message> {
    container(
        row![
            text(format!("{label}:")).size(11).color(color!(0x666666)),
            text(value.to_string()).size(11),
        ]
        .spacing(4)
        .align_y(iced::Alignment::Center),
    )
    .padding([3, 8])
    .style(|_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(color!(0x1a1a2e))),
        border: iced::Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    })
    .into()
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn truncate_path(path: &Path, max_chars: usize) -> String {
    let s = path.display().to_string();
    let char_count = s.chars().count();
    if char_count > max_chars {
        let skip = char_count - (max_chars - 3);
        let truncated: String = s.chars().skip(skip).collect();
        format!("...{truncated}")
    } else {
        s
    }
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1_000;
    const MB: u64 = 1_000 * KB;
    const GB: u64 = 1_000 * MB;
    const TB: u64 = 1_000 * GB;

    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{}h {}m {}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else if secs > 0 {
        format!("{}.{}s", secs, d.subsec_millis() / 100)
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Reveal a path in the system file explorer.
/// - macOS: `open -R` (selects the file in Finder)
/// - Windows: uses raw_arg to pass `/select,path` exactly as explorer expects
/// - Linux: opens the parent directory
fn reveal_path(path: &Path) {
    use std::process::Command;

    if cfg!(target_os = "macos") {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    } else if cfg!(target_os = "windows") {
        reveal_path_windows(path);
    } else {
        if let Some(parent) = path.parent() {
            let _ = opener::open(parent);
        }
    }
}

#[cfg(windows)]
fn reveal_path_windows(path: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    // Strip \\?\ UNC prefix that canonicalize adds — explorer doesn't understand it.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path_str = resolved.display().to_string();
    let clean_path = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);

    // raw_arg passes the string directly to CreateProcess without Rust adding extra quotes.
    // explorer.exe expects exactly: /select,"C:\path with spaces\file"
    let _ = Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", clean_path))
        .spawn();
}

#[cfg(not(windows))]
fn reveal_path_windows(_path: &Path) {}
