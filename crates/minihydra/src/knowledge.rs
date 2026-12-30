use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nix_daemon::{Flight, FlightGuard, PathInfo, SingleFlight};
use nix_store_path::StorePath;
use tracing::{debug, warn};

use crate::builder::Builder;
use crate::fleet::Fleet;
use crate::pool::BuilderId;
use crate::store::BuilderConn;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Site {
	Local,
	Builder(BuilderId),
	Attic,
	Substituter(usize),
}

impl Site {
	pub fn is_daemon(self) -> bool {
		matches!(self, Self::Local | Self::Builder(_))
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Presence {
	#[default]
	Unknown,
	Absent,
	Present,
}

pub(crate) struct Described {
	pub nar_size: u64,
	pub references: Vec<StorePath>,
	pub site: Site,
}

type Guard = FlightGuard<Arc<Described>>;

#[derive(Default)]
struct Row {
	stamp: Cell<u32>,
	cells: Vec<Presence>,
}

impl Deref for Row {
	type Target = Vec<Presence>;

	fn deref(&self) -> &Vec<Presence> {
		&self.cells
	}
}

impl DerefMut for Row {
	fn deref_mut(&mut self) -> &mut Vec<Presence> {
		&mut self.cells
	}
}

#[derive(Default)]
struct Table {
	at: HashMap<StorePath, Row>,
	builders: Vec<Option<u32>>,
	epoch: u32,
}

impl Table {
	fn row(&self, path: &StorePath) -> Option<&Row> {
		let row = self.at.get(path)?;
		row.stamp.set(self.epoch);
		Some(row)
	}

	fn row_mut(&mut self, path: &StorePath) -> &mut Row {
		let epoch = self.epoch;
		let row = self.at.entry(path.clone()).or_default();
		row.stamp.set(epoch);
		row
	}

	fn live(&self) -> impl Iterator<Item = BuilderId> + '_ {
		self.builders
			.iter()
			.enumerate()
			.filter_map(|(slot, generation)| {
				generation.map(|generation| BuilderId::new(slot, generation))
			})
	}
}

fn read(row: &[Presence], column: usize) -> Presence {
	row.get(column).copied().unwrap_or_default()
}

fn write(row: &mut Vec<Presence>, column: usize, presence: Presence) {
	if row.len() <= column {
		row.resize(column + 1, Presence::Unknown);
	}
	row[column] = presence;
}

pub(crate) struct Eviction {
	pub rows_evicted: usize,
	pub rows_kept: usize,
	pub infos_evicted: usize,
}

pub(crate) struct Knowledge {
	substituters: usize,
	table: Mutex<Table>,
	infos: SingleFlight<StorePath, Arc<Described>>,
}

impl Knowledge {
	pub fn new(substituters: usize) -> Self {
		Self {
			substituters,
			table: Mutex::default(),
			infos: SingleFlight::default(),
		}
	}

	fn lock(&self) -> MutexGuard<'_, Table> {
		self.table.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn builder_column(&self, id: BuilderId) -> usize {
		2 + self.substituters + id.slot()
	}

	fn column(&self, table: &Table, site: Site) -> Option<usize> {
		Some(match site {
			Site::Local => 0,
			Site::Attic => 1,
			Site::Substituter(index) => 2 + index,
			Site::Builder(id) => {
				if table.builders.get(id.slot()).copied().flatten() != Some(id.generation()) {
					return None;
				}
				self.builder_column(id)
			}
		})
	}

	pub fn epoch(&self) -> u32 {
		self.lock().epoch
	}

	pub fn advance(&self) -> u32 {
		let mut table = self.lock();
		table.epoch += 1;
		table.epoch
	}

	pub fn evict(&self, older_than: u32) -> Eviction {
		let (rows_evicted, kept) = {
			let mut table = self.lock();
			let before = table.at.len();
			table.at.retain(|_, row| row.stamp.get() >= older_than);
			let kept: HashSet<StorePath> = table.at.keys().cloned().collect();
			(before - kept.len(), kept)
		};
		let infos_evicted = self.infos.retain(|path, _| kept.contains(path));
		Eviction {
			rows_evicted,
			rows_kept: kept.len(),
			infos_evicted,
		}
	}

	pub fn attach(&self, id: BuilderId) {
		let column = self.builder_column(id);
		let mut table = self.lock();
		if table.builders.len() <= id.slot() {
			table.builders.resize(id.slot() + 1, None);
		}
		table.builders[id.slot()] = Some(id.generation());
		for row in table.at.values_mut() {
			if let Some(cell) = row.get_mut(column) {
				*cell = Presence::Unknown;
			}
		}
	}

	pub fn detach(&self, id: BuilderId) {
		let column = self.builder_column(id);
		let mut table = self.lock();
		if table.builders.get(id.slot()).copied().flatten() != Some(id.generation()) {
			return;
		}
		table.builders[id.slot()] = None;
		for row in table.at.values_mut() {
			if let Some(cell) = row.get_mut(column) {
				*cell = Presence::Unknown;
			}
		}
	}

	fn presence(&self, site: Site, path: &StorePath) -> Presence {
		let table = self.lock();
		let Some(column) = self.column(&table, site) else {
			return Presence::Unknown;
		};
		table
			.row(path)
			.map(|row| read(row, column))
			.unwrap_or_default()
	}

	// Several jobs probe the same builder, and each probe only covers its
	// own graph - overwriting would drop what an earlier job learned, and worse, would forget
	// outputs `mark_valid` recorded after that job built them.
	pub fn learn(&self, site: Site, present: &HashSet<StorePath>, asked: &[StorePath]) {
		let mut table = self.lock();
		let Some(column) = self.column(&table, site) else {
			return;
		};
		for path in asked {
			let row = table.row_mut(path);
			if present.contains(path) {
				write(row, column, Presence::Present);
			} else if read(row, column) == Presence::Unknown {
				write(row, column, Presence::Absent);
			}
		}
	}

	pub fn learn_present(&self, site: Site, paths: &[StorePath]) {
		let mut table = self.lock();
		let Some(column) = self.column(&table, site) else {
			return;
		};
		for path in paths {
			write(table.row_mut(path), column, Presence::Present);
		}
	}

	pub fn learn_infos(&self, site: Site, infos: &[PathInfo]) {
		for info in infos {
			self.infos.insert(
				info.path.clone(),
				Arc::new(Described {
					nar_size: info.nar_size,
					references: info.references.clone(),
					site,
				}),
			);
		}
		if site.is_daemon() {
			let paths: Vec<StorePath> = infos.iter().map(|info| info.path.clone()).collect();
			self.learn_present(site, &paths);
		}
	}

	pub fn known(&self, site: Site, path: &StorePath) -> bool {
		self.presence(site, path) != Presence::Unknown
	}

	pub fn present(&self, site: Site, path: &StorePath) -> bool {
		self.presence(site, path) == Presence::Present
	}

	/// Whether the path is on this builder or already heading there, as far as this run knows. The
	/// answer errs towards absence - a path the prepass never asked about reads as missing - which
	/// only costs placement accuracy.
	pub fn holds(&self, id: BuilderId, builder: &Builder, path: &StorePath) -> bool {
		self.present(Site::Builder(id), path) || builder.store().claims().held(path)
	}

	pub fn holder_of_all(&self, paths: &[StorePath]) -> Option<BuilderId> {
		if paths.is_empty() {
			return None;
		}
		let table = self.lock();
		table.live().find(|id| {
			let column = self.builder_column(*id);
			paths.iter().all(|path| {
				table
					.row(path)
					.is_some_and(|row| read(row, column) == Presence::Present)
			})
		})
	}

	pub fn anywhere(&self, path: &StorePath) -> bool {
		self.lock()
			.row(path)
			.is_some_and(|row| row.contains(&Presence::Present))
	}

	fn holder(
		&self,
		table: &Table,
		path: &StorePath,
		exclude: Option<BuilderId>,
	) -> Option<BuilderId> {
		let row = table.row(path)?;
		table
			.live()
			.filter(|id| Some(*id) != exclude)
			.find(|id| read(row, self.builder_column(*id)) == Presence::Present)
	}

	/// Where each already produced ath lives, so a builder that needs it can pull it from the machine
	/// that made it instead of assuming it is somewhere convenient.
	pub fn producer(&self, path: &StorePath, exclude: Option<BuilderId>) -> Option<BuilderId> {
		self.holder(&self.lock(), path, exclude)
	}

	/// Splits paths into the ones a builder is known to hold and the ones nothing produced, which are available from
	/// a substituter because that is why they were never built.
	pub fn by_producer(
		&self,
		paths: &[StorePath],
		exclude: Option<BuilderId>,
	) -> (HashMap<BuilderId, Vec<StorePath>>, Vec<StorePath>) {
		let mut mine: HashMap<BuilderId, Vec<StorePath>> = HashMap::new();
		let mut elsewhere = Vec::new();
		let table = self.lock();
		for path in paths {
			match self.holder(&table, path, exclude) {
				Some(id) => mine.entry(id).or_default().push(path.clone()),
				None => elsewhere.push(path.clone()),
			}
		}
		(mine, elsewhere)
	}

	pub fn best_site(&self, path: &StorePath) -> Option<Site> {
		let table = self.lock();
		let row = table.row(path)?;
		let present = |column: usize| read(row, column) == Presence::Present;
		if let Some(id) = table.live().find(|id| present(self.builder_column(*id))) {
			return Some(Site::Builder(id));
		}
		if present(0) {
			return Some(Site::Local);
		}
		if present(1) {
			return Some(Site::Attic);
		}
		(0..self.substituters)
			.find(|index| present(2 + index))
			.map(Site::Substituter)
	}

	pub fn summary<'a>(&self, paths: impl Iterator<Item = &'a StorePath>) -> [usize; 4] {
		let table = self.lock();
		let mut summary = [0usize; 4];
		for path in paths {
			let Some(row) = table.row(path) else {
				continue;
			};
			let present = |column: usize| read(row, column) == Presence::Present;
			summary[0] += usize::from(present(0));
			summary[1] += usize::from(table.live().any(|id| present(self.builder_column(id))));
			summary[2] += usize::from(present(1));
			summary[3] += usize::from((0..self.substituters).any(|index| present(2 + index)));
		}
		summary
	}

	fn undescribed(&self, roots: &[StorePath]) -> Vec<(StorePath, Option<Site>)> {
		self.infos
			.with(|look: &dyn Fn(&StorePath) -> Option<Arc<Described>>| {
				let mut seen = HashSet::new();
				let mut stack: Vec<(StorePath, Option<Site>)> =
					roots.iter().map(|path| (path.clone(), None)).collect();
				let mut out = Vec::new();
				while let Some((path, from)) = stack.pop() {
					if !seen.insert(path.clone()) {
						continue;
					}
					match look(&path) {
						Some(entry) => stack.extend(
							entry
								.references
								.iter()
								.map(|reference| (reference.clone(), Some(entry.site))),
						),
						None => out.push((path, from)),
					}
				}
				out
			})
	}

	pub fn paths(&self, roots: &[StorePath]) -> Vec<StorePath> {
		self.infos
			.with(|look: &dyn Fn(&StorePath) -> Option<Arc<Described>>| {
				let mut seen = HashSet::new();
				let mut stack: Vec<StorePath> = roots.to_vec();
				let mut out = Vec::new();
				while let Some(path) = stack.pop() {
					if !seen.insert(path.clone()) {
						continue;
					}
					if let Some(entry) = look(&path) {
						stack.extend(entry.references.iter().cloned());
					}
					out.push(path);
				}
				out
			})
	}

	pub fn nar_bytes(&self, paths: &[StorePath]) -> Option<u64> {
		paths
			.iter()
			.map(|path| self.infos.get(path).map(|info| info.nar_size))
			.sum()
	}

	pub fn described(&self, roots: &[StorePath]) -> Vec<(StorePath, Arc<Described>)> {
		self.infos
			.with(|look: &dyn Fn(&StorePath) -> Option<Arc<Described>>| {
				let mut seen = HashSet::new();
				let mut stack: Vec<StorePath> = roots.to_vec();
				let mut out = Vec::new();
				while let Some(path) = stack.pop() {
					if !seen.insert(path.clone()) {
						continue;
					}
					if let Some(entry) = look(&path) {
						stack.extend(entry.references.iter().cloned());
						out.push((path, entry));
					}
				}
				out
			})
	}

	pub fn missing_bytes(&self, roots: &[StorePath], held: impl Fn(&StorePath) -> bool) -> u64 {
		self.infos
			.with(|look: &dyn Fn(&StorePath) -> Option<Arc<Described>>| {
				let mut seen = HashSet::new();
				let mut stack: Vec<StorePath> = roots.to_vec();
				let mut bytes = 0;
				while let Some(path) = stack.pop() {
					if !seen.insert(path.clone()) || held(&path) {
						continue;
					}
					if let Some(entry) = look(&path) {
						bytes += entry.nar_size;
						stack.extend(entry.references.iter().cloned());
					}
				}
				bytes
			})
	}

	pub async fn describe(&self, roots: &[StorePath], fleet: &Fleet) {
		let mut frontier: Vec<(StorePath, Site)> = Vec::new();
		for (path, from) in self.undescribed(roots) {
			match from.or_else(|| self.best_site(&path)) {
				Some(site) => frontier.push((path, site)),
				None => debug!("{path} is nowhere this run knows of, so its size stays unknown"),
			}
		}

		let mut local_conn: Option<BuilderConn> = None;
		while !frontier.is_empty() {
			let mut owned: HashMap<Site, Vec<(StorePath, Guard)>> = HashMap::new();
			let mut waiting = Vec::new();
			for (path, site) in frontier.drain(..) {
				match self.infos.claim(&path) {
					Flight::Won(guard) => owned.entry(site).or_default().push((path, guard)),
					Flight::Wait(waiter) => waiting.push((path, site, waiter)),
					Flight::Done(_) => {}
				}
			}

			let mut next: Vec<(StorePath, Site)> = Vec::new();
			for (site, batch) in owned {
				let paths: Vec<StorePath> = batch.iter().map(|(path, _)| path.clone()).collect();
				let infos = match fleet.infos_at(site, &paths, &mut local_conn).await {
					Ok(infos) => infos,
					Err(e) => {
						warn!("sizing {} paths for placement: {e:#}", paths.len());
						continue;
					}
				};
				next.extend(
					infos
						.iter()
						.flat_map(|info| info.references.iter().map(|r| (r.clone(), site))),
				);
				self.learn_infos(site, &infos);
				drop(batch);
			}
			for (path, site, waiter) in waiting {
				match waiter.settled().await {
					Some(entry) => next.extend(
						entry
							.references
							.iter()
							.map(|reference| (reference.clone(), entry.site)),
					),
					None => next.push((path, site)),
				}
			}
			next.sort_by(|a, b| a.0.cmp(&b.0));
			next.dedup_by(|a, b| a.0 == b.0);
			next.retain(|(path, _)| self.infos.get(path).is_none());
			frontier = next;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use nix_daemon::PathInfo;
	use nix_store_path::StorePath;

	use super::{Knowledge, Site};
	use crate::pool::BuilderId;
	use crate::testing::out;

	const B0: BuilderId = BuilderId::fixed(0);
	const B1: BuilderId = BuilderId::fixed(1);

	fn info(path: &str, nar_size: u64, references: &[&str]) -> PathInfo {
		PathInfo {
			path: out(path),
			deriver: None,
			nar_hash: String::new(),
			references: references.iter().map(|r| out(r)).collect(),
			registration_time: 0,
			nar_size,
			ultimate: false,
			sigs: Vec::new(),
			ca: None,
		}
	}

	fn empty() -> Knowledge {
		let knowledge = Knowledge::new(1);
		knowledge.attach(B0);
		knowledge.attach(B1);
		knowledge
	}

	fn sample() -> Knowledge {
		let knowledge = empty();
		knowledge.learn_infos(
			Site::Local,
			&[
				info("wrapper", 4, &["env", "wrapper"]),
				info("env", 10, &["torch", "model"]),
				info("torch", 100, &["python"]),
				info("model", 1000, &[]),
			],
		);
		knowledge
	}

	fn owned(paths: &[&str]) -> Vec<StorePath> {
		paths.iter().map(|p| out(p)).collect()
	}

	#[test]
	fn counts_whole_closure_when_nothing_is_held() {
		let knowledge = sample();
		assert_eq!(
			knowledge.missing_bytes(&owned(&["wrapper"]), |_| false),
			1114
		);
	}

	#[test]
	fn held_path_prunes_its_closure() {
		let knowledge = sample();
		let roots = owned(&["wrapper"]);
		assert_eq!(
			knowledge.missing_bytes(&roots, |path| *path == out("env")),
			4
		);
		assert_eq!(
			knowledge.missing_bytes(&roots, |path| *path == out("torch")),
			1014
		);
	}

	#[test]
	fn undescribed_leaves_are_reported_with_their_parent_site() {
		let knowledge = sample();
		let mut leaves = knowledge.undescribed(&owned(&["wrapper", "orphan"]));
		leaves.sort_by(|a, b| a.0.cmp(&b.0));
		assert_eq!(
			leaves,
			vec![(out("orphan"), None), (out("python"), Some(Site::Local))]
		);
	}

	#[test]
	fn paths_cover_the_reachable_set_once() {
		let knowledge = sample();
		let mut paths = knowledge.paths(&owned(&["wrapper"]));
		paths.sort();
		assert_eq!(
			paths,
			owned(&["env", "model", "python", "torch", "wrapper"])
		);
	}

	#[test]
	fn learn_never_downgrades_present() {
		let knowledge = empty();
		let path = owned(&["x"]);
		knowledge.learn_present(Site::Builder(B0), &path);
		knowledge.learn(Site::Builder(B0), &HashSet::new(), &path);
		assert!(knowledge.present(Site::Builder(B0), &out("x")));
		knowledge.learn(Site::Builder(B1), &HashSet::new(), &path);
		assert!(knowledge.known(Site::Builder(B1), &out("x")));
		assert!(!knowledge.present(Site::Builder(B1), &out("x")));
		assert!(!knowledge.known(Site::Local, &out("x")));
	}

	#[test]
	fn by_producer_excludes_destination() {
		let knowledge = empty();
		knowledge.learn_present(Site::Builder(B0), &owned(&["a", "b"]));
		knowledge.learn_present(Site::Builder(B1), &owned(&["a"]));
		let (mine, elsewhere) = knowledge.by_producer(&owned(&["a", "b", "c"]), Some(B0));
		assert_eq!(mine.get(&B1), Some(&owned(&["a"])));
		assert_eq!(mine.get(&B0), None);
		assert_eq!(elsewhere, owned(&["b", "c"]));
		assert_eq!(knowledge.producer(&out("a"), None), Some(B0));
		assert_eq!(knowledge.producer(&out("a"), Some(B0)), Some(B1));
	}

	#[test]
	fn detached_builder_is_forgotten_and_stale_writes_ignored() {
		let knowledge = empty();
		knowledge.learn_present(Site::Builder(B0), &owned(&["a"]));
		knowledge.detach(B0);
		assert!(!knowledge.present(Site::Builder(B0), &out("a")));
		knowledge.learn_present(Site::Builder(B0), &owned(&["b"]));
		assert!(
			!knowledge.anywhere(&out("b")),
			"writes for a detached builder are dropped"
		);

		let reborn = BuilderId::new(0, 1);
		knowledge.attach(reborn);
		assert!(
			!knowledge.present(Site::Builder(reborn), &out("a")),
			"a new builder in the slot starts empty"
		);
		knowledge.learn_present(Site::Builder(B0), &owned(&["c"]));
		assert!(
			!knowledge.anywhere(&out("c")),
			"the old generation stays dead"
		);
		assert_eq!(knowledge.holder_of_all(&owned(&["a"])), None);
	}

	#[test]
	fn rows_grow_when_builders_join_late() {
		let knowledge = Knowledge::new(1);
		knowledge.learn_present(Site::Local, &owned(&["a"]));
		let late = BuilderId::new(5, 0);
		knowledge.attach(late);
		assert!(!knowledge.known(Site::Builder(late), &out("a")));
		knowledge.learn_present(Site::Builder(late), &owned(&["a"]));
		assert_eq!(knowledge.best_site(&out("a")), Some(Site::Builder(late)));
		assert!(knowledge.present(Site::Local, &out("a")));
	}

	#[test]
	fn best_site_prefers_builders_then_local() {
		let knowledge = empty();
		knowledge.learn_present(Site::Local, &owned(&["a", "b", "c"]));
		knowledge.learn_present(Site::Builder(B1), &owned(&["a"]));
		knowledge.learn_present(Site::Attic, &owned(&["c", "d"]));
		knowledge.learn_present(Site::Substituter(0), &owned(&["d", "e"]));
		assert_eq!(knowledge.best_site(&out("a")), Some(Site::Builder(B1)));
		assert_eq!(knowledge.best_site(&out("b")), Some(Site::Local));
		assert_eq!(knowledge.best_site(&out("c")), Some(Site::Local));
		assert_eq!(knowledge.best_site(&out("d")), Some(Site::Attic));
		assert_eq!(knowledge.best_site(&out("e")), Some(Site::Substituter(0)));
		assert_eq!(knowledge.best_site(&out("f")), None);
		assert!(knowledge.anywhere(&out("e")));
		assert!(!knowledge.anywhere(&out("f")));
		assert_eq!(knowledge.holder_of_all(&owned(&["a"])), Some(B1));
		assert_eq!(knowledge.holder_of_all(&owned(&["a", "b"])), None);
	}
}
