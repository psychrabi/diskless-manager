//! Progress protocol between the privileged Linux image worker and the server.
//!
//! The worker shares its standard output with package tools, so each progress
//! record is a line of its own with a prefix those tools do not print. Anything
//! else, including a malformed record, is ordinary output and is ignored.

use serde::{Deserialize, Serialize};
use std::io::{IsTerminal, Write};

const PREFIX: &[u8] = b"@@diskless-image-progress@@ ";
/// Longer lines are never progress and must not accumulate in memory.
const MAX_LINE_BYTES: usize = 4096;

/// Steps of checking an ISO or building an image, in the order they happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxImageStep {
    WaitingForBuild,
    VerifyingIso,
    InspectingIso,
    CreatingImage,
    PreparingDisk,
    CopyingFiles,
    InstallingPackages,
    ConfiguringBoot,
    Finishing,
    PublishingImage,
}

impl LinuxImageStep {
    /// Only these steps happen inside the worker, so only these may come from it.
    fn is_worker_step(self) -> bool {
        (Self::PreparingDisk..=Self::Finishing).contains(&self)
    }

    fn label(self) -> &'static str {
        match self {
            Self::WaitingForBuild => "Waiting for another build",
            Self::VerifyingIso => "Verifying the ISO",
            Self::InspectingIso => "Reading the ISO",
            Self::CreatingImage => "Creating the image",
            Self::PreparingDisk => "Preparing the disk",
            Self::CopyingFiles => "Copying system files",
            Self::InstallingPackages => "Installing boot packages",
            Self::ConfiguringBoot => "Setting up startup",
            Self::Finishing => "Finishing",
            Self::PublishingImage => "Publishing the image",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProgress {
    pub step: LinuxImageStep,
    /// Present only where the share of finished work is really known.
    pub percent: Option<u8>,
}

/// Print a record for the server, or plain words for a person at a terminal.
/// Progress is advisory: failing to print it must not fail the build.
pub(super) fn report(step: LinuxImageStep, percent: Option<u8>) {
    let mut stdout = std::io::stdout().lock();
    let record = if stdout.is_terminal() {
        match percent {
            Some(percent) => format!("{}: {percent}%\n", step.label()).into_bytes(),
            None => format!("{}\n", step.label()).into_bytes(),
        }
    } else {
        encode(WorkerProgress { step, percent })
    };
    let _ = stdout.write_all(&record).and_then(|()| stdout.flush());
}

fn encode(progress: WorkerProgress) -> Vec<u8> {
    // A tool may have left an unfinished line, so start a new one.
    let mut record = b"\n".to_vec();
    record.extend_from_slice(PREFIX);
    record.extend(serde_json::to_vec(&progress).expect("progress contains only JSON values"));
    record.push(b'\n');
    record
}

fn decode(line: &[u8]) -> Option<WorkerProgress> {
    let progress: WorkerProgress = serde_json::from_slice(line.strip_prefix(PREFIX)?).ok()?;
    (progress.step.is_worker_step() && progress.percent.unwrap_or(0) <= 100).then_some(progress)
}

/// Splits a byte stream into lines ended by a newline or a carriage return.
#[derive(Default)]
struct Lines {
    line: Vec<u8>,
    too_long: bool,
}

impl Lines {
    fn push(&mut self, chunk: &[u8], mut on_line: impl FnMut(&[u8])) {
        for &byte in chunk {
            if matches!(byte, b'\n' | b'\r') {
                if !self.too_long {
                    on_line(&self.line);
                }
                self.line.clear();
                self.too_long = false;
            } else if self.line.len() < MAX_LINE_BYTES {
                self.line.push(byte);
            } else {
                self.too_long = true;
            }
        }
    }
}

/// Finds worker progress records in output that arrives in arbitrary chunks.
#[derive(Default)]
pub struct WorkerProgressParser(Lines);

impl WorkerProgressParser {
    pub fn push(&mut self, chunk: &[u8], mut on_progress: impl FnMut(WorkerProgress)) {
        self.0.push(chunk, |line| {
            if let Some(progress) = decode(line) {
                on_progress(progress);
            }
        });
    }
}

/// Reads the overall percentage from `rsync --info=progress2` output and
/// reports it only when it grows.
#[derive(Default)]
pub(super) struct RsyncProgress {
    lines: Lines,
    last: Option<u8>,
}

impl RsyncProgress {
    pub(super) fn push(&mut self, chunk: &[u8], mut on_percent: impl FnMut(u8)) {
        let last = &mut self.last;
        self.lines.push(chunk, |line| {
            let Some(percent) = rsync_percent(line) else {
                return;
            };
            if Some(percent) > *last {
                *last = Some(percent);
                on_percent(percent);
            }
        });
    }
}

/// A progress line is `<bytes> <percent>% <rate> <time> ...`.
fn rsync_percent(line: &[u8]) -> Option<u8> {
    let mut fields = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
    let bytes = fields.next()?;
    if !bytes.starts_with(|first: char| first.is_ascii_digit()) {
        return None;
    }
    let percent = fields.next()?.strip_suffix('%')?.parse().ok()?;
    (percent <= 100 && fields.next()?.ends_with("B/s")).then_some(percent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(chunks: &[&[u8]]) -> Vec<WorkerProgress> {
        let mut parser = WorkerProgressParser::default();
        let mut found = Vec::new();
        for chunk in chunks {
            parser.push(chunk, |progress| found.push(progress));
        }
        found
    }

    fn copying(percent: u8) -> WorkerProgress {
        WorkerProgress {
            step: LinuxImageStep::CopyingFiles,
            percent: Some(percent),
        }
    }

    #[test]
    fn records_survive_any_chunking_and_unfinished_tool_output() {
        let mut output = b"Reading package lists... 42%".to_vec();
        output.extend(encode(copying(7)));
        output.extend(b"Setting up grub (1/3)\r");
        output.extend(encode(copying(8)));
        for size in 1..output.len() {
            let chunks: Vec<_> = output.chunks(size).collect();
            assert_eq!(parse(&chunks), [copying(7), copying(8)], "size {size}");
        }
    }

    #[test]
    fn package_output_and_malformed_records_are_not_progress() {
        let prefix = String::from_utf8(PREFIX.to_vec()).unwrap();
        for line in [
            "Progress: [ 42%]".to_owned(),
            r#"{"step":"copying_files","percent":42}"#.to_owned(),
            format!(
                "echo {prefix}{}",
                r#"{"step":"copying_files","percent":42}"#
            ),
            format!("{prefix}garbage"),
            format!("{prefix}{}", r#"{"step":"copying_files","percent":101}"#),
            format!("{prefix}{}", r#"{"step":"unknown","percent":1}"#),
            // The server alone decides when an image is published.
            format!(
                "{prefix}{}",
                r#"{"step":"publishing_image","percent":null}"#
            ),
        ] {
            assert!(parse(&[line.as_bytes(), b"\n"]).is_empty(), "{line}");
        }
        assert!(parse(&[&[0xff, 0xfe, b'\n']]).is_empty());
    }

    #[test]
    fn an_endless_line_is_dropped_and_later_records_are_still_found() {
        let mut parser = WorkerProgressParser::default();
        for _ in 0..1000 {
            parser.push(&[b'x'; 1024], |_| panic!("not progress"));
        }
        assert!(parser.0.line.len() <= MAX_LINE_BYTES);
        let mut found = Vec::new();
        parser.push(&encode(copying(9)), |progress| found.push(progress));
        assert_eq!(found, [copying(9)]);
    }

    #[test]
    fn rsync_percentages_only_grow() {
        let output: &[u8] = b"\r         32,768   0%    0.00kB/s    0:00:00  \
            \r     30,000,000  33%  810.00MB/s    0:00:00 (xfr#1, to-chk=2/4)\
            \r     20,000,000  21%  810.00MB/s    0:00:00 (xfr#2, to-chk=2/4)\
            \rrsync: 99% made up\n50% done\n\
            \r     90,000,000 100%  666.00MB/s    0:00:00 (xfr#3, to-chk=0/4)\n";
        for size in [1, 3, 64, output.len()] {
            let mut progress = RsyncProgress::default();
            let mut percentages = Vec::new();
            for chunk in output.chunks(size) {
                progress.push(chunk, |percent| percentages.push(percent));
            }
            assert_eq!(percentages, [0, 33, 100], "size {size}");
        }
    }
}
