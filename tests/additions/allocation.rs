use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use elysiandb::memory;

const PRODUCERS: usize = 1000;
const CONSUMERS: usize = 8;
const BUFFERS: usize = 20;
const SETTLE_TRIES: usize = 100;

fn settled() -> i64 {
    let mut last = memory::allocated();
    for _ in 0..SETTLE_TRIES {
        thread::sleep(Duration::from_millis(20));
        let now = memory::allocated();
        if now == last {
            return now;
        }
        last = now;
    }

    last
}

#[test]
fn test_memory_freed_by_other_threads_brings_the_count_back() {
    let _serial = crate::serial();
    let start = settled();

    {
        let mut senders = Vec::with_capacity(CONSUMERS);
        let mut consumers = Vec::with_capacity(CONSUMERS);
        for _ in 0..CONSUMERS {
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            senders.push(tx);
            consumers.push(thread::spawn(move || {
                let mut freed = 0usize;
                for buf in rx {
                    freed += buf.len();
                    drop(buf);
                }
                freed
            }));
        }

        let producers: Vec<_> = (0..PRODUCERS)
            .map(|i| {
                let tx = senders[i % CONSUMERS].clone();
                thread::spawn(move || {
                    for j in 0..BUFFERS {
                        let buf = vec![1u8; 64 + (i * 7 + j * 131) % 4096];
                        if tx.send(buf).is_err() {
                            panic!("a consumer stopped");
                        }
                    }
                })
            })
            .collect();
        drop(senders);

        for p in producers {
            if p.join().is_err() {
                panic!("a producer panicked");
            }
        }
        let mut freed = 0usize;
        for c in consumers {
            match c.join() {
                Ok(n) => freed += n,
                Err(_) => panic!("a consumer panicked"),
            }
        }
        assert!(freed > 0);
    }

    assert_eq!(settled(), start);
}
