//! A file changed on two devices: what the service says of it.

use super::*;
use wasl_ipc::proto::Request;
use wasl_store::ConflictRecord;

/// Runs both until neither has anything new for the other.
async fn settle(a: &Node, b: &Node) {
    for _ in 0..3 {
        for n in [a, b] {
            assert_eq!(
                RunStatus::Success,
                n.daemon.run("p", Trigger::Manual).await.status
            );
        }
    }
}

fn write_at(n: &Node, text: &str, secs: u64) {
    let file = n.root.join("note.txt");
    std::fs::write(&file, text).unwrap();
    let t = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs);
    let open = std::fs::File::options().write(true).open(file).unwrap();
    open.set_modified(t).unwrap();
}

/// The service's answer to `request`, as an app reads it.
async fn ask<T: serde::de::DeserializeOwned>(n: &Node, request: Request) -> T {
    serde_json::from_value(n.daemon.handle(request).await.unwrap()).unwrap()
}

/// Both versions were kept as two files, and no app said so: the folder was "up to date" and Problems
/// was empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_changed_on_two_devices_needs_the_person_and_is_in_the_history() {
    let (a, b) = pair_up().await;
    write_at(&a, "base", 0);
    settle(&a, &b).await;
    write_at(&a, "from the laptop", 100);
    write_at(&b, "from the desktop", 160);
    settle(&a, &b).await;
    assert_eq!(2, std::fs::read_dir(&a.root).unwrap().count());

    let status = a.daemon.folder_statuses(Lang::En).unwrap().remove(0);
    let needs: Vec<_> = status.needs_you.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(vec!["folder.conflicts"], needs);
    assert_eq!(1, status.counts.conflicts);
    let open: Vec<ConflictRecord> = ask(&a, Request::OpenConflicts { pair_id: None }).await;
    assert_eq!(1, open.len());
    assert_eq!("note.txt", open[0].key);
    assert_eq!(
        (true, Some("Desktop")),
        (open[0].between_devices, open[0].other_device.as_deref())
    );
    // The person is asked once, not on each device.
    let open: Vec<ConflictRecord> = ask(&b, Request::OpenConflicts { pair_id: None }).await;
    assert!(open.is_empty(), "{open:?}");

    let runs = a.daemon.store.lock().runs(Some("p"), 20).unwrap();
    let with: Vec<_> = runs.iter().filter(|r| r.stats.conflicts > 0).collect();
    assert_eq!(1, with.len(), "one run counts it");
    for (lang, word) in [(Lang::En, "two devices"), (Lang::Ar, "جهازين")] {
        let log = a.daemon.engine.run_log(&with[0].id, lang).unwrap();
        let said: Vec<_> = log.iter().filter_map(|e| e.words.as_ref()).collect();
        assert_eq!(1, said.len(), "{log:?}");
        assert!(
            said[0].text.contains("note.txt") && said[0].text.contains(word),
            "{}",
            said[0].text
        );
        assert!(!said[0].text.contains("Drive"), "{}", said[0].text);
    }
}
