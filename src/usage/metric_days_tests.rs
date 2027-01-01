//! The days of the series book, flushed at most [`MAX_ROWS`] a job.

use super::*;
use crate::metrics::{
    HashKey, Kind, SeriesKey,
    cap::{Book, Caps},
    otlp_attributes,
};

/// A book with a series of each of 1,001 projects on one day.
fn book_of_1001() -> Arc<Book> {
    let book = Arc::new(Book::new(HashKey::new([7; 32])));
    book.set_caps(Caps::default());
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    let series = SeriesKey::new("app", Kind::Counter, "", attrs).expect("series");
    let day: Date = "2026-11-24".parse().unwrap();
    for project in 1..=1_001 {
        book.admit(day, project, &series);
    }
    book
}

/// The size of the next metric-days job the flush puts in `inbox`,
/// within 10 s, and its write.
async fn next_days(inbox: &crossbeam_channel::Receiver<store::Write>) -> (usize, store::Write) {
    let wait = async {
        loop {
            if let Ok(write) = inbox.try_recv() {
                return write;
            }
            tokio::task::yield_now().await;
        }
    };
    let write = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("the flush sends the next job within 10 s");
    let Job::MetricDays(days) = &write.job else {
        panic!("a metric-days job");
    };
    (days.len(), write)
}

fn flushing(
    book: &Arc<Book>,
    sender: store::Sender,
) -> tokio::task::JoinHandle<Result<(), Refused>> {
    let days = IndexDays {
        metrics: Some(Arc::clone(book)),
        ..IndexDays::default()
    };
    tokio::spawn(async move { flush(&Counter::default(), &days, &sender).await })
}

#[tokio::test]
async fn a_flush_of_1001_metric_days_writes_500_500_and_1() {
    let (sender, inbox) = crossbeam_channel::bounded(1);
    let book = book_of_1001();
    let task = flushing(&book, sender);
    let mut sizes = Vec::new();
    for _ in 0..3 {
        let (n, write) = next_days(&inbox).await;
        sizes.push(n);
        write.done.send(Ok(())).unwrap();
    }
    assert!(task.await.unwrap().is_ok());
    assert_eq!(sizes, [500, 500, 1]);
    assert_eq!(book.take_days(), []);
}

#[tokio::test]
async fn metric_days_the_writer_failed_go_back_with_those_not_sent() {
    let (sender, inbox) = crossbeam_channel::bounded(1);
    let book = book_of_1001();
    let task = flushing(&book, sender);
    let (_, write) = next_days(&inbox).await;
    write.done.send(Ok(())).unwrap();
    let (_, write) = next_days(&inbox).await;
    write.done.send(Err("disk I/O error".into())).unwrap();
    assert!(task.await.unwrap().is_err());
    assert_eq!(book.take_days().len(), 501, "the failed 500 and the last");
}
