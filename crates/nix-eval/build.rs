use bindgen::{
	RustEdition,
	callbacks::{ItemInfo, ParseCallbacks},
};
use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
struct StripPrefix;
impl ParseCallbacks for StripPrefix {
	fn item_name(&self, name: ItemInfo<'_>) -> Option<String> {
		name.name.strip_prefix("nix_").map(ToOwned::to_owned)
	}
}

fn pkg_config(args: &[&str]) -> Vec<String> {
	let pkg_config = env::var("PKG_CONFIG").unwrap_or_else(|_| "pkg-config".to_owned());
	let output = Command::new(&pkg_config)
		.args(args)
		.output()
		.unwrap_or_else(|e| panic!("run {pkg_config}: {e}"));
	assert!(
		output.status.success(),
		"{pkg_config} {args:?}: {}",
		String::from_utf8_lossy(&output.stderr),
	);
	String::from_utf8(output.stdout)
		.expect("pkg-config output is utf-8")
		.split_whitespace()
		.map(ToOwned::to_owned)
		.collect()
}

fn link_nix(package: &str) -> Vec<PathBuf> {
	println!("cargo:rerun-if-env-changed=PKG_CONFIG");
	println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
	let mut libs = Vec::new();
	for flag in pkg_config(&["--libs", package]) {
		if let Some(dir) = flag.strip_prefix("-L") {
			println!("cargo:rustc-link-search=native={dir}");
		} else if let Some(lib) = flag.strip_prefix("-l") {
			if lib.starts_with("nix") {
				libs.push(format!("static:-bundle={lib}"));
			} else {
				libs.push(lib.to_owned());
			}
		} else if flag.starts_with('/') {
			let file = Path::new(&flag);
			let dir = file.parent().expect("library file has parent");
			let name = file
				.file_name()
				.and_then(|name| name.to_str())
				.and_then(|name| name.strip_prefix("lib"))
				.unwrap_or_else(|| panic!("unsupported library path {flag}"));
			let lib = if let Some(lib) = name.strip_suffix(".a") {
				format!("static:-bundle={lib}")
			} else if let Some((lib, _)) = name.split_once(".so") {
				lib.to_owned()
			} else {
				panic!("unsupported library path {flag}")
			};
			println!("cargo:rustc-link-search=native={}", dir.display());
			libs.push(lib);
		}
	}
	let mut seen = HashSet::new();
	libs.reverse();
	libs.retain(|lib| seen.insert(lib.clone()));
	for lib in libs.iter().rev() {
		println!("cargo:rustc-link-lib={lib}");
	}
	pkg_config(&["--cflags-only-I", package])
		.into_iter()
		.filter_map(|flag| flag.strip_prefix("-I").map(PathBuf::from))
		.collect()
}

fn main() {
	// Link nix C++ libraries for cxx
	let include_paths = link_nix("nix-flake-c");

	let mut bridges = vec!["src/lib.rs", "src/watch.rs"];
	let mut sources = vec!["src/lib.cc", "src/watch.cc"];
	if env::var_os("CARGO_FEATURE_PROGRESS").is_some() {
		bridges.push("src/evaluation.rs");
		sources.push("src/evaluation.cc");
	}
	cxx_build::bridges(bridges)
		.files(sources)
		.std("c++23")
		.compile("nix-eval");

	println!("cargo:rerun-if-changed=src/lib.cc");
	println!("cargo:rerun-if-changed=src/lib.hh");
	println!("cargo:rerun-if-changed=src/watch.cc");
	println!("cargo:rerun-if-changed=src/watch.hh");
	println!("cargo:rerun-if-changed=src/evaluation.cc");
	println!("cargo:rerun-if-changed=src/evaluation.hh");

	//
	let mut libnix = bindgen::builder()
		.rust_edition(RustEdition::Edition2024)
		.header_contents(
			"nix.h",
			"
				#define GC_THREADS
				#include <gc/gc.h>
				#include <nix_api_expr.h>
				#include <nix_api_store.h>
				#include <nix_api_flake.h>
				#include <nix_api_fetchers.h>
				#include <nix_api_util.h>
				#include <nix_api_value.h>
			",
		)
		.parse_callbacks(Box::new(StripPrefix));

	for header in include_paths {
		libnix = libnix.clang_arg(format!("-I{}", header.to_str().expect("path is utf-8")));
	}

	let mut out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
	out.push("bindings.rs");
	libnix
		.generate()
		.expect("generate bindings")
		.write_to_file(out)
		.expect("write bindings");
}
