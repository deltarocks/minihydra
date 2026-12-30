use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use anyhow::Result;
use nix_eval::{
	Value, await_in_nix, gc_now, gc_register_my_thread, gc_unregister_my_thread,
	init_tokio_for_nix, nix_go_json,
};
use tokio::runtime::Builder;
use tokio::task::{spawn_blocking, yield_now};

mod common;

const HOSTS: usize = 8;
const SECRETS: usize = 10;

async fn generate(host: usize, secret: usize) -> Result<()> {
	let generator = Value::eval(&format!(
		r#"{{ parts = builtins.genList (i: {{ name = "${{toString i}}-{host}-{secret}"; }}) 100; }}"#
	))?;
	yield_now().await;
	let parts: Vec<serde_json::Value> = nix_go_json!(generator.parts);
	if secret % 5 == 0 {
		gc_now();
	}
	assert_eq!(parts.len(), 100);
	for (i, part) in parts.iter().enumerate() {
		assert_eq!(part["name"], format!("{i}-{host}-{secret}"));
	}
	Ok(())
}

#[test]
fn awaited_work_may_use_nix_values() -> Result<()> {
	let _store = common::OwnStore::open();
	let runtime = Arc::new(
		Builder::new_multi_thread()
			.enable_all()
			.on_thread_start(gc_register_my_thread)
			.on_thread_stop(gc_unregister_my_thread)
			.build()?,
	);
	init_tokio_for_nix(runtime.clone());

	runtime.block_on(async {
		let done = Arc::new(AtomicBool::new(false));
		let collecting = spawn_blocking({
			let done = done.clone();
			move || {
				while !done.load(Ordering::Relaxed) {
					gc_now();
					sleep(Duration::from_millis(20));
				}
			}
		});
		let hosts: Vec<_> = (0..HOSTS)
			.map(|host| {
				spawn_blocking(move || {
					(0..SECRETS).try_for_each(|secret| await_in_nix(generate(host, secret)))
				})
			})
			.collect();
		for host in hosts {
			host.await??;
		}
		done.store(true, Ordering::Relaxed);
		collecting.await?;
		Ok(())
	})
}
