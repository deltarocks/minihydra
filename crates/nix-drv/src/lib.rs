mod aterm;

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context as _, Result, bail};
use nix_store_path::{DrvPath, StoreDir, StorePath};

pub const STRUCTURED_ATTRS_KEY: &str = "__json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrvOutput {
	InputAddressed {
		path: StorePath,
	},
	CaFixed {
		path: StorePath,
		method_algo: String,
		hash: String,
	},
	CaFloating {
		method_algo: String,
	},
	Impure {
		method_algo: String,
	},
	Deferred,
}

impl DrvOutput {
	pub fn path(&self) -> Option<&StorePath> {
		match self {
			Self::InputAddressed { path } | Self::CaFixed { path, .. } => Some(path),
			Self::CaFloating { .. } | Self::Impure { .. } | Self::Deferred => None,
		}
	}

	fn parse(out: aterm::Output, store_dir: &StoreDir) -> Result<Self> {
		let path = (!out.path.is_empty())
			.then(|| path_in(store_dir, &out.path))
			.transpose()?;
		Ok(match (path, out.hash_algo.is_empty(), out.hash.as_str()) {
			(Some(path), true, "") => Self::InputAddressed { path },
			(Some(path), false, hash) if !hash.is_empty() => Self::CaFixed {
				path,
				method_algo: out.hash_algo,
				hash: out.hash,
			},
			(None, false, "impure") => Self::Impure {
				method_algo: out.hash_algo,
			},
			(None, false, "") => Self::CaFloating {
				method_algo: out.hash_algo,
			},
			(None, true, "") => Self::Deferred,
			_ => bail!(
				"output {} has an unknown shape ({:?}, {:?}, {:?})",
				out.name,
				out.path,
				out.hash_algo,
				out.hash
			),
		})
	}
}

#[derive(Debug, Clone)]
pub struct DrvNode {
	pub name: String,
	pub system: String,
	pub builder: String,
	pub args: Vec<String>,
	pub env: HashMap<String, String>,
	pub structured_attrs: Option<serde_json::Value>,
	pub required_system_features: Vec<String>,
	pub input_drvs: HashMap<DrvPath, Vec<String>>,
	pub input_srcs: Vec<StorePath>,
	pub outputs: HashMap<String, DrvOutput>,
}

impl DrvNode {
	pub fn parse(drv_path: &DrvPath, text: &str) -> Result<Self> {
		let store_dir = drv_path.store();
		let parsed = aterm::parse(text).with_context(|| format!("parsing {drv_path}"))?;
		let input_drvs = parsed
			.input_drvs
			.into_iter()
			.map(|(path, outputs)| Ok((DrvPath::try_from(path_in(store_dir, &path)?)?, outputs)))
			.collect::<Result<_>>()
			.with_context(|| format!("reading the input derivations of {drv_path}"))?;
		let input_srcs = parsed
			.input_srcs
			.iter()
			.map(|path| path_in(store_dir, path))
			.collect::<Result<_>>()
			.with_context(|| format!("reading the input sources of {drv_path}"))?;
		let outputs = parsed
			.outputs
			.into_iter()
			.map(|out| Ok((out.name.clone(), DrvOutput::parse(out, store_dir)?)))
			.collect::<Result<_>>()
			.with_context(|| format!("reading the outputs of {drv_path}"))?;
		let env: HashMap<String, String> = parsed.env.into_iter().collect();
		let structured_attrs = env
			.get(STRUCTURED_ATTRS_KEY)
			.map(|json| serde_json::from_str(json))
			.transpose()
			.with_context(|| format!("reading the structured attributes of {drv_path}"))?;
		let required_system_features = required_system_features(&env, structured_attrs.as_ref());
		Ok(Self {
			name: drv_path.drv_name().to_owned(),
			system: parsed.platform,
			builder: parsed.builder,
			args: parsed.args,
			env,
			structured_attrs,
			required_system_features,
			input_drvs,
			input_srcs,
			outputs,
		})
	}

	pub fn output_path(&self, name: &str) -> Option<&StorePath> {
		self.outputs.get(name).and_then(DrvOutput::path)
	}
}

fn required_system_features(
	env: &HashMap<String, String>,
	structured_attrs: Option<&serde_json::Value>,
) -> Vec<String> {
	if let Some(attrs) = structured_attrs
		&& let Some(features) = attrs
			.get("requiredSystemFeatures")
			.and_then(|v| v.as_array())
	{
		return features
			.iter()
			.filter_map(|v| v.as_str().map(str::to_owned))
			.collect();
	}
	env.get("requiredSystemFeatures")
		.map(|features| features.split_whitespace().map(str::to_owned).collect())
		.unwrap_or_default()
}

fn path_in(store_dir: &StoreDir, path: &str) -> Result<StorePath> {
	let path = StorePath::parse(path)?;
	if path.store() != store_dir {
		bail!("{path} is not in {store_dir:?}");
	}
	Ok(path)
}

pub trait DrvSource {
	fn read(&mut self, drv_path: &DrvPath) -> Result<String>;
}

pub struct LocalStore;

impl DrvSource for LocalStore {
	fn read(&mut self, drv_path: &DrvPath) -> Result<String> {
		std::fs::read_to_string(drv_path.to_string()).with_context(|| format!("reading {drv_path}"))
	}
}

#[derive(Debug, Clone)]
pub struct DrvGraph {
	pub root: DrvPath,
	pub nodes: HashMap<DrvPath, DrvNode>,
}

impl DrvGraph {
	pub fn resolve(drv_path: &DrvPath) -> Result<Self> {
		Self::resolve_many(std::slice::from_ref(drv_path))
	}

	pub fn resolve_many(roots: &[DrvPath]) -> Result<Self> {
		Self::resolve_from(&mut LocalStore, roots)
	}

	pub fn resolve_from(source: &mut impl DrvSource, roots: &[DrvPath]) -> Result<Self> {
		let Some(root) = roots.first().cloned() else {
			bail!("no derivations to resolve");
		};
		let mut nodes = HashMap::new();
		let mut queue = VecDeque::new();
		let mut visited = HashSet::new();
		for drv_path in roots {
			if visited.insert(drv_path.clone()) {
				queue.push_back(drv_path.clone());
			}
		}
		while let Some(path) = queue.pop_front() {
			let node = DrvNode::parse(&path, &source.read(&path)?)?;
			for dep in node.input_drvs.keys() {
				if visited.insert(dep.clone()) {
					queue.push_back(dep.clone());
				}
			}
			nodes.insert(path, node);
		}
		Ok(Self { root, nodes })
	}

	pub fn wanted_outputs(&self, root_outputs: &[String]) -> HashMap<DrvPath, Vec<String>> {
		let mut wanted: HashMap<DrvPath, HashSet<String>> = HashMap::new();
		wanted.insert(self.root.clone(), root_outputs.iter().cloned().collect());

		let mut queue: VecDeque<DrvPath> = VecDeque::new();
		queue.push_back(self.root.clone());
		while let Some(path) = queue.pop_front() {
			let Some(node) = self.nodes.get(&path) else {
				continue;
			};
			for (dep_path, dep_outputs) in &node.input_drvs {
				let entry = wanted.entry(dep_path.clone()).or_default();
				let mut changed = false;
				for o in dep_outputs {
					if entry.insert(o.clone()) {
						changed = true;
					}
				}
				if changed {
					queue.push_back(dep_path.clone());
				}
			}
		}

		wanted
			.into_iter()
			.map(|(k, v)| {
				let mut v: Vec<_> = v.into_iter().collect();
				v.sort();
				(k, v)
			})
			.collect()
	}
}

#[cfg(test)]
mod tests;
