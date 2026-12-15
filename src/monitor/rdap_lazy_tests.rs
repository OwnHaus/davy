//! The RDAP task of a server is built only when a monitor first names a
//! domain, and one that cannot be built is tried once.

use super::checkin_store_tests::ms;
use super::rdap_task::{Lazy, Step, TIMEOUT, Task};
use super::rdap_task_tests::{NOW, Rig, bootstrap_url, client};
use crate::net::Reach;
use std::{cell::Cell, rc::Rc};

#[tokio::test]
async fn the_task_is_built_when_a_monitor_first_names_a_domain_and_then_asks() {
    let rig = Rig::new().await;
    let built = Rc::new(Cell::new(0));
    let task = Task::with_client(
        client(&rig.root, Reach::Public),
        bootstrap_url(rig.registry.port),
        TIMEOUT,
    );
    let mut lazy = Lazy::new({
        let built = Rc::clone(&built);
        move || {
            built.set(built.get() + 1);
            Ok(task)
        }
    });
    assert_eq!(rig.lazy_step(&mut lazy, ms(NOW)).await, Step::Idle);
    assert_eq!(built.get(), 0);
    rig.monitor("api", "example.com");
    assert_eq!(rig.lazy_step(&mut lazy, ms(NOW)).await, Step::Asked);
    assert_eq!(rig.registry.paths(), ["/dns.json"]);
    assert_eq!(built.get(), 1);
    rig.stop().await;
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_task_that_cannot_be_built_is_tried_once_and_leaves_domain_expiry_off() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::new(8);
    let installed = crate::self_report::install(&sink);
    let rig = Rig::new().await;
    rig.monitor("api", "example.com");
    let built = Rc::new(Cell::new(0));
    let mut lazy = Lazy::new({
        let built = Rc::clone(&built);
        move || -> anyhow::Result<Task> {
            built.set(built.get() + 1);
            anyhow::bail!("the addresses of this host were not read")
        }
    });
    assert_eq!(rig.lazy_step(&mut lazy, ms(NOW)).await, Step::Idle);
    assert_eq!(rig.lazy_step(&mut lazy, ms(NOW)).await, Step::Idle);
    assert_eq!(built.get(), 1);
    assert_eq!(rig.registry.paths(), [] as [&str; 0]);
    drop(installed);
    let said: Vec<_> = lines
        .try_iter()
        .filter(|l| l.component == "monitor")
        .map(|l| (l.level, l.message))
        .collect();
    assert_eq!(
        said,
        [(
            crate::logs::LogLevel::Warn,
            "domain expiry is off, as the RDAP task cannot start: \
             the addresses of this host were not read"
                .to_owned()
        )]
    );
    rig.stop().await;
}
