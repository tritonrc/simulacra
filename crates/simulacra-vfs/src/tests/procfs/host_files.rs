use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use simulacra_types::{FsMutation, Precondition, VfsError, VirtualFs};

use super::super::common::{capture_spans, field_matches};
use super::common::{
    assert_permission_denied, make_procfs, make_procfs_child, make_procfs_over, procfs_read_str,
};
use crate::MemoryFs;
use crate::procfs::{HostProcFile, HostProcFiles, ProcFs};

/// Counts its reads and answers with the count, or fails.
#[derive(Default)]
struct Counter {
    reads: AtomicUsize,
    down: bool,
}

impl HostProcFile for Counter {
    fn read(&self) -> Result<Vec<u8>, VfsError> {
        let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.down {
            return Err(VfsError::DeadlineExceeded("host is slow".into()));
        }
        Ok(n.to_string().into_bytes())
    }
}

fn files(name: &str, file: Arc<Counter>) -> HostProcFiles {
    HostProcFiles::from([(name.to_owned(), file as Arc<dyn HostProcFile>)])
}

fn with_usage(file: Arc<Counter>) -> ProcFs<MemoryFs> {
    with_usage_over(MemoryFs::new(), file)
}

fn with_usage_over<V: VirtualFs>(inner: V, file: Arc<Counter>) -> ProcFs<V> {
    match make_procfs_over(inner).with_host_files(files("usage", file)) {
        Ok(fs) => fs,
        Err(error) => panic!("usage is a free name: {error}"),
    }
}

#[test]
fn a_host_file_is_read_afresh_by_any_spelling_of_its_path() {
    let fs = with_usage(Arc::default());
    let spellings = [
        "/proc/usage",
        "proc/usage",
        "//proc//usage",
        "/x/../proc/./usage",
    ];
    for (n, path) in spellings.into_iter().enumerate() {
        assert_eq!(procfs_read_str(&fs, path), (n + 1).to_string(), "{path}");
    }
    assert!(matches!(
        fs.read("/proc/usage/x"),
        Err(VfsError::NotFound(_))
    ));
}

#[test]
fn listing_and_stat_find_a_host_file_without_reading_it() {
    let file = Arc::new(Counter {
        down: true,
        ..Default::default()
    });
    let fs = with_usage(Arc::clone(&file));
    let names = fs.list_dir("/proc").unwrap();
    assert_eq!(names.last().unwrap(), "usage");
    assert_eq!(names.len(), 8);
    assert_eq!(fs.list_dir_bounded("/proc").unwrap().entries, names);
    let stat = fs.metadata("/proc/usage").unwrap();
    assert!(stat.is_file && !stat.is_dir && stat.size == 0);
    assert!(fs.exists("/proc/usage"));
    assert_eq!(file.reads.load(Ordering::SeqCst), 0);
}

#[test]
fn a_host_files_error_reaches_the_reader_as_it_is() {
    let fs = with_usage(Arc::new(Counter {
        down: true,
        ..Default::default()
    }));
    assert!(matches!(
        fs.read("/proc/usage"),
        Err(VfsError::DeadlineExceeded(why)) if why == "host is slow"
    ));
}

#[test]
fn an_unregistered_name_is_not_found_whatever_the_inner_filesystem_holds() {
    let inner = MemoryFs::new();
    inner.write("/proc/usage", b"hidden").unwrap();
    inner.write("/proc/tools/secret", b"hidden").unwrap();
    let fs = make_procfs_over(inner);
    for path in ["/proc/usage", "/proc/tools/secret"] {
        assert!(
            matches!(fs.read(path), Err(VfsError::NotFound(_))),
            "{path}"
        );
        assert!(!fs.exists(path), "{path}");
    }
    assert!(!fs.list_dir("/proc").unwrap().contains(&"usage".to_owned()));

    let nested = make_procfs_over(with_usage(Arc::default()));
    assert!(matches!(
        nested.read("/proc/usage"),
        Err(VfsError::NotFound(_))
    ));
}

#[test]
fn a_host_file_wins_over_an_inner_file_of_the_same_path() {
    let inner = MemoryFs::new();
    inner.write("/proc/usage", b"hidden").unwrap();
    let fs = with_usage_over(inner, Arc::default());
    assert_eq!(procfs_read_str(&fs, "/proc/usage"), "1");
}

#[test]
fn a_name_proc_uses_or_that_is_not_one_segment_is_refused() {
    for name in [
        "agent",
        "budget",
        "capabilities",
        "hooks",
        "mailbox",
        "session",
        "tools",
    ] {
        assert!(
            matches!(
                make_procfs().with_host_files(files(name, Arc::default())),
                Err(VfsError::AlreadyExists(_))
            ),
            "{name}"
        );
    }
    for name in ["", ".", "..", "a/b", "/usage"] {
        assert!(
            make_procfs()
                .with_host_files(files(name, Arc::default()))
                .is_err(),
            "{name:?}"
        );
    }
}

#[test]
fn every_mutation_touching_a_host_file_is_refused_and_changes_nothing() {
    // The host file hides the inner one, so the inner filesystem is checked itself.
    let inner: Arc<dyn VirtualFs> = Arc::new(MemoryFs::new());
    inner.write("/proc/usage", b"stored").unwrap();
    let fs = with_usage_over(Arc::clone(&inner), Arc::default());
    fs.write("/a", b"1").unwrap();
    let usage = "/proc/usage";
    let write = |path: &str| FsMutation::Write {
        path: path.into(),
        data: b"x".to_vec(),
        precondition: Precondition::Unconditional,
    };
    let refused = [
        fs.write(usage, b"x"),
        fs.write_if(usage, b"x", Precondition::Unconditional),
        fs.write_if(usage, b"x", Precondition::MustBeAbsent),
        fs.mkdir(usage),
        fs.remove(usage),
        fs.rename("/a", usage),
        fs.rename(usage, "/b"),
        fs.apply_batch(&[write("/b"), write(usage)]),
    ];
    for (n, result) in refused.into_iter().enumerate() {
        assert_permission_denied(&result.expect_err(&format!("mutation {n}")));
    }
    assert_eq!(inner.read("/a").unwrap(), b"1");
    assert!(!inner.exists("/b"));
    assert_eq!(inner.read(usage).unwrap(), b"stored");
}

#[test]
fn the_mailbox_stats_as_a_directory_before_anything_is_written_to_it() {
    let fs = make_procfs_child();
    assert!(fs.metadata("/proc/mailbox").unwrap().is_dir);
    assert!(fs.exists("/proc/mailbox"));
    assert!(matches!(
        fs.metadata("/proc/mailbox/report.md"),
        Err(VfsError::NotFound(_))
    ));
    assert!(!fs.exists("/proc/mailbox/report.md"));
}

#[test]
fn every_host_file_reads_under_one_category() {
    let fs = make_procfs()
        .with_host_files(files("tenant-4711", Arc::default()))
        .ok()
        .unwrap();
    let (_, spans) = capture_spans(|| fs.read("/proc/tenant-4711").map(|_| ()));
    let span = spans
        .iter()
        .find(|span| span.name == "simulacra_procfs_read")
        .expect("a procfs read span");
    assert!(
        field_matches(span, "simulacra.procfs.category", "host"),
        "{span:#?}"
    );
}
