mod scanner;

use iced::futures::channel::mpsc;
use iced::widget::{button, column, container, progress_bar, row, rule, scrollable, text};
use iced::{Element, Length, Task, Theme};
use scanner::{DirEntry, ScanPhase, ScanProgress, scan_with_progress};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn main() -> iced::Result {
    iced::application(DiskScanner::boot, DiskScanner::update, DiskScanner::view)
        .title("Disk Scanner")
        .theme(DiskScanner::theme)
        .window_size((900.0, 600.0))
        .run()
}

#[derive(Debug, Clone)]
enum Message {
    SelectFolder,
    FolderSelected(Option<PathBuf>),
    ScanProgress(ScanProgress),
    CancelScan,
    NavigateInto(PathBuf),
    NavigateUp,
}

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
                if let Some(current) = &self.current_path {
                    self.history.push(current.clone());
                }
                self.current_path = Some(path);
            }
            Message::NavigateUp => {
                if let Some(prev) = self.history.pop() {
                    self.current_path = Some(prev);
                }
            }
        }
        Task::none()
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

    fn view(&self) -> Element<'_, Message> {
        let header = row![
            text("Disk Scanner").size(24),
            if self.scanning {
                button("Cancel")
                    .on_press(Message::CancelScan)
                    .padding([8, 16])
                    .style(button::danger)
            } else {
                button("Select Folder")
                    .on_press(Message::SelectFolder)
                    .padding([8, 16])
            },
        ]
        .spacing(20)
        .align_y(iced::Alignment::Center);

        let content: Element<Message> = if self.scanning {
            self.view_scanning()
        } else if let (Some(root), Some(current_path)) = (&self.root, &self.current_path) {
            if let Some(entry) = Self::find_entry(root, current_path) {
                self.view_directory(entry, root)
            } else {
                text("Directory not found").into()
            }
        } else if let Some(progress) = &self.progress {
            if progress.phase == ScanPhase::Cancelled {
                column![
                    text("Scan cancelled").size(18),
                    text(format!(
                        "Scanned {} files, {} dirs ({}) before cancellation",
                        format_count(progress.files_found),
                        format_count(progress.dirs_found),
                        format_size(progress.bytes_found),
                    ))
                    .size(14),
                ]
                .spacing(8)
                .into()
            } else {
                self.view_welcome()
            }
        } else {
            self.view_welcome()
        };

        container(
            column![header, rule::horizontal(1), content]
                .spacing(15)
                .padding(20),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_welcome(&self) -> Element<'_, Message> {
        column![
            text("Welcome to Disk Scanner").size(20),
            text("Select a folder to analyze disk space usage.").size(14),
        ]
        .spacing(10)
        .into()
    }

    fn view_scanning(&self) -> Element<'_, Message> {
        let Some(progress) = &self.progress else {
            return column![
                text("Starting scan...").size(16),
                progress_bar(0.0..=1.0, 0.0),
            ]
            .spacing(10)
            .into();
        };

        let elapsed = progress.elapsed;
        let elapsed_str = format_duration(elapsed);

        let rate = if elapsed.as_secs_f64() > 0.0 {
            (progress.files_found + progress.dirs_found) as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };

        let current_display = truncate_path(&progress.current_path, 80);

        let phase_label = match &progress.phase {
            ScanPhase::Counting => "Scanning (parallel)...",
            ScanPhase::Building => "Building tree...",
            _ => "Scanning...",
        };

        // Progress fraction based on bytes scanned vs disk used
        let (fraction, pct_text) = if progress.disk_used_bytes > 0
            && matches!(progress.phase, ScanPhase::Counting)
        {
            let frac =
                (progress.bytes_found as f64 / progress.disk_used_bytes as f64).min(1.0);
            (frac as f32, format!("{:.1}%", frac * 100.0))
        } else if matches!(progress.phase, ScanPhase::Building) {
            (1.0, "100%".to_string())
        } else {
            (0.0, "0.0%".to_string())
        };

        let stats_row1 = row![
            stat_box("Files Found", &format_count(progress.files_found)),
            stat_box("Directories", &format_count(progress.dirs_found)),
            stat_box("Size Found", &format_size(progress.bytes_found)),
        ]
        .spacing(15);

        let stats_row2 = row![
            stat_box("Elapsed", &elapsed_str),
            stat_box("Scan Rate", &format!("{:.0} entries/s", rate)),
            stat_box("Errors", &format_count(progress.errors)),
        ]
        .spacing(15);

        let stats_row3 = row![
            stat_box("Disk Total", &format_size(progress.disk_total_bytes)),
            stat_box("Disk Used", &format_size(progress.disk_used_bytes)),
            stat_box("Disk Free", &format_size(progress.disk_free_bytes)),
        ]
        .spacing(15);

        // Fixed-width percentage text so the progress bar doesn't jitter
        let progress_row = row![
            text(pct_text).size(14).width(60),
            progress_bar(0.0..=1.0, fraction),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center);

        column![
            text(phase_label).size(18),
            progress_row,
            stats_row1,
            stats_row2,
            stats_row3,
            rule::horizontal(1),
            row![
                text("Current:").size(12),
                text(current_display).size(12),
            ]
            .spacing(6),
        ]
        .spacing(12)
        .into()
    }

    fn view_directory(&self, entry: &DirEntry, root: &DirEntry) -> Element<'_, Message> {
        let nav = row![
            if !self.history.is_empty() {
                button("Back")
                    .on_press(Message::NavigateUp)
                    .padding([6, 12])
            } else {
                button("Back").padding([6, 12])
            },
            text(entry.path.display().to_string()).size(14),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center);

        let scan_time = self
            .progress
            .as_ref()
            .map(|p| format_duration(p.elapsed))
            .unwrap_or_default();

        let summary_row = row![
            stat_box("Total Size", &format_size(entry.size)),
            stat_box("Files", &format_count(entry.file_count)),
            stat_box("Subdirs", &format_count(entry.dir_count)),
            stat_box(
                "% of Scanned",
                &if root.size > 0 {
                    format!("{:.1}%", entry.size as f64 / root.size as f64 * 100.0)
                } else {
                    "N/A".to_string()
                }
            ),
        ]
        .spacing(15);

        let disk_row = if let Some(p) = &self.progress {
            row![
                stat_box("Disk Total", &format_size(p.disk_total_bytes)),
                stat_box("Disk Used", &format_size(p.disk_used_bytes)),
                stat_box("Disk Free", &format_size(p.disk_free_bytes)),
                stat_box(
                    "% of Disk Used",
                    &if p.disk_used_bytes > 0 {
                        format!("{:.1}%", entry.size as f64 / p.disk_used_bytes as f64 * 100.0)
                    } else {
                        "N/A".to_string()
                    }
                ),
            ]
            .spacing(15)
        } else {
            row![].spacing(15)
        };

        let errors_line: Element<Message> = if entry.error_count > 0 {
            text(format!(
                "{} permission/read errors in this tree",
                entry.error_count
            ))
            .size(12)
            .into()
        } else {
            text("").size(1).into()
        };

        let col_header = container(
            row![
                text("Name").size(12).width(Length::FillPortion(4)),
                text("Size").size(12).width(Length::FillPortion(1)),
                text("%").size(12).width(Length::FillPortion(1)),
                text("Proportion").size(12).width(Length::FillPortion(2)),
            ]
            .spacing(10),
        )
        .padding([4, 8]);

        // Children are already sorted by size desc from tree build
        let items: Element<Message> = if entry.children.is_empty() {
            text("Empty directory").size(14).into()
        } else {
            let rows: Vec<Element<Message>> = entry
                .children
                .iter()
                .take(200)
                .map(|child| self.view_entry_row(child, entry.size))
                .collect();

            scrollable(column(rows).spacing(1))
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };

        let mut col = column![
            nav, summary_row, disk_row, errors_line, rule::horizontal(1), col_header, items
        ]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill);

        if !scan_time.is_empty() {
            col = col.push(text(format!("Scan completed in {scan_time}")).size(11));
        }

        col.into()
    }

    fn view_entry_row(&self, child: &DirEntry, parent_size: u64) -> Element<'_, Message> {
        let fraction = if parent_size > 0 {
            child.size as f32 / parent_size as f32
        } else {
            0.0
        };
        let pct = fraction * 100.0;

        let icon = if child.is_dir { "D" } else { "F" };

        let detail = if child.is_dir {
            format!(
                "{} | {} files, {} dirs",
                format_size(child.size),
                format_count(child.file_count),
                format_count(child.dir_count),
            )
        } else {
            format_size(child.size)
        };

        let label = row![
            text(format!("[{icon}] {}", child.name)).width(Length::FillPortion(4)),
            text(detail).width(Length::FillPortion(1)),
            text(format!("{pct:.1}%")).width(Length::FillPortion(1)),
            progress_bar(0.0..=1.0, fraction).length(Length::FillPortion(2)),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center);

        if child.is_dir {
            button(label)
                .on_press(Message::NavigateInto(child.path.clone()))
                .width(Length::Fill)
                .padding([4, 8])
                .style(button::text)
                .into()
        } else {
            container(label)
                .width(Length::Fill)
                .padding([4, 8])
                .into()
        }
    }
}

fn stat_box<'a>(label: &str, value: &str) -> Element<'a, Message> {
    container(
        column![
            text(label.to_string()).size(11),
            text(value.to_string()).size(16),
        ]
        .spacing(2),
    )
    .padding([8, 12])
    .width(Length::Fill)
    .into()
}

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
    // Decimal (SI) units — matches macOS Finder, Disk Utility, and Apple conventions.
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
