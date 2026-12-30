use anyhow::Result;
use nix_eval::{Value, configure_default_store, configure_evaluator};

mod common;

#[test]
fn pure_evaluator() -> Result<()> {
	let _store = common::OwnStore::open();
	configure_evaluator(&[
		(c"pure-eval", c"true"),
		(c"allow-import-from-derivation", c"false"),
	])?;
	assert_eq!(Value::eval(r#"builtins.getEnv "PATH""#)?.to_string()?, "");
	let outside = Value::eval("builtins.readFile /etc/hosts").err();
	assert!(format!("{:#}", outside.expect("refused")).contains("pure evaluation mode"));
	let import = Value::eval(
		r#"import (derivation { name = "ifd"; system = "x86_64-linux"; builder = "/bin/sh"; })"#,
	)
	.err();
	assert!(format!("{:#}", import.expect("refused")).contains("allow-import-from-derivation"));
	assert!(configure_evaluator(&[]).is_err());
	assert!(configure_default_store("auto").is_err());
	Ok(())
}
