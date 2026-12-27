use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result, anyhow, bail};
use nix_daemon::{StoreReadFactory, StoreWrite as _, StoreWriteFactory, try_in_span};
use nix_remote_store::AtticCache;
use nix_store_path::StorePath;
use tracing::{debug, warn};

use std::sync::Arc;

use crate::builder::Builder;
use crate::copy::{Budgeted, reporting};
use crate::fleet::Fleet;
use crate::knowledge::Site;
use crate::pool::BuilderId;
use crate::span::work_span;
use crate::store::{BuilderStore, NEGATIVE_TTL};
use crate::target::Target;

pub(crate) enum Dst<'a> {
	Local,
	Builder {
		id: BuilderId,
		builder: &'a Arc<Builder>,
	},
	Foreign {
		name: &'a str,
		store: &'a BuilderStore,
	},
	Attic,
}

enum Sink<'a> {
	Store(&'a BuilderStore),
	Attic(&'a AtticCache),
}

impl Dst<'_> {
	fn name(&self) -> &str {
		match self {
			Dst::Local => "local",
			Dst::Builder { builder, .. } => &builder.name,
			Dst::Foreign { name, .. } => name,
			Dst::Attic => "attic",
		}
	}

	fn exclude(&self) -> Option<BuilderId> {
		match self {
			Dst::Builder { id, .. } => Some(*id),
			_ => None,
		}
	}

	fn site(&self) -> Option<Site> {
		match self {
			Dst::Local => Some(Site::Local),
			Dst::Builder { id, .. } => Some(Site::Builder(*id)),
			Dst::Attic => Some(Site::Attic),
			Dst::Foreign { .. } => None,
		}
	}

	fn sink<'f>(&'f self, fleet: &'f Fleet) -> Result<Sink<'f>> {
		Ok(match self {
			Dst::Local => Sink::Store(&fleet.local),
			Dst::Builder { builder, .. } => Sink::Store(builder.store()),
			Dst::Foreign { store, .. } => Sink::Store(store),
			Dst::Attic => Sink::Attic(fleet.attic.as_ref().ok_or_else(|| {
				anyhow!("the result was supposed to go to the cache, but no cache is configured")
			})?),
		})
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
	AlreadyThere,
	FromAttic,
	FromSubstituters,
	ViaAttic,
	DstSubstitutes,
	FromLocal,
	FromTarget,
	LocalRelay,
	FromProducers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leftover {
	Fatal,
	Debug,
}

pub(crate) struct Policy {
	pub steps: &'static [Step],
	pub leftover: Leftover,
}

/// Makes the roots valid in the local store: fleet needs them here to gc-root and to relay onwards.
/// Nothing may have built them - a fully cached closure is skipped end to end - so substitution and
/// copying from a producer are both possible sources.
pub(crate) const REALISE_LOCALLY: Policy = Policy {
	steps: &[
		Step::AlreadyThere,
		// The result is a transfer like any other, so in transport mode it goes through the cache too. It
		// also has to: a direct copy carries only the builder's own signature, and a daemon that does not
		// trust that key refuses the path, while the same path taken from attic arrives signed by the cache.
		Step::ViaAttic,
		Step::FromProducers,
		Step::FromTarget,
		// The rest were never built anywhere because a substituter already had them, so ask the local
		// store to fetch them the way `nix build` would.
		Step::DstSubstitutes,
	],
	leftover: Leftover::Fatal,
};

/// Makes the roots valid on a store that never took part in the build - the deploy target. The local
/// store is deliberately not involved: relaying through it doubles the transfer and leaves the
/// coordinator holding a closure it has no use for.
pub(crate) const REALISE_ON: Policy = Policy {
	steps: &[
		Step::AlreadyThere,
		// Same trade as anywhere else in transport mode, except the win is bigger here: the closure never
		// passes through this process at all.
		Step::ViaAttic,
		// Whatever a public cache already has, the target fetches itself rather than taking it from us.
		Step::DstSubstitutes,
		Step::FromLocal,
		Step::LocalRelay,
		Step::FromProducers,
	],
	leftover: Leftover::Fatal,
};

/// Gets the roots into the cache and no further. Whoever wants them - the deploy target - substitutes
/// them from there, so nothing is copied machine to machine at all.
pub(crate) const PUSH_ROOTS: Policy = Policy {
	steps: &[
		Step::FromProducers,
		// Nothing built these, so some substituter has them and the target can reach that substituter the
		// same way we would. Pushing them anyway is only possible when this machine happens to hold them.
		Step::FromLocal,
		Step::FromTarget,
	],
	leftover: Leftover::Debug,
};

pub(crate) const TRANSFER: Policy = Policy {
	steps: &[
		// The caches are asked before anyone streams bytes: first the fleet cache, then whatever
		// substituters nix is configured with, in order. What a cache holds comes from it with full copy
		// progress instead of being substituted opaquely by the target's daemon.
		Step::FromAttic,
		Step::FromSubstituters,
		// The cache as transport: push what is missing, then pull it back down onto the target. This trades
		// a direct machine to machine copy for two cache transfers, which pays off when the same path is
		// wanted by several builders or when they cannot reach each other.
		Step::ViaAttic,
		// Copies paths no substituter could provide into `dst`, from the local store when it has them and
		// from the builder that made them otherwise.
		Step::FromLocal,
		Step::FromTarget,
		Step::LocalRelay,
		Step::FromProducers,
	],
	leftover: Leftover::Fatal,
};

pub(crate) async fn ensure(
	fleet: &Fleet,
	dst: Dst<'_>,
	paths: &[StorePath],
	policy: Policy,
	why: &str,
	target: Option<&Target<'_>>,
) -> Result<()> {
	let mut rest: Vec<StorePath> = paths.to_vec();
	for step in policy.steps {
		if rest.is_empty() {
			break;
		}
		rest = match step {
			Step::AlreadyThere => {
				let present = valid_on(fleet, &dst, &rest, false).await?;
				without(rest, &present)
			}
			Step::FromAttic => match fleet.attic_uploading() {
				Some(attic) => {
					let hits = rest
						.iter()
						.filter(|path| fleet.knowledge.present(Site::Attic, path))
						.cloned()
						.collect();
					from_cache(fleet, why, Site::Attic, attic, hits, &dst, rest).await
				}
				None => rest,
			},
			Step::FromSubstituters => {
				for (index, cache) in fleet.substituters.iter().enumerate() {
					if rest.is_empty() {
						break;
					}
					let hits = rest
						.iter()
						.filter(|path| fleet.knowledge.present(Site::Substituter(index), path))
						.cloned()
						.collect();
					rest = from_cache(
						fleet,
						why,
						Site::Substituter(index),
						cache,
						hits,
						&dst,
						rest,
					)
					.await;
				}
				rest
			}
			Step::ViaAttic => match fleet.attic_transport() {
				Some(attic) => match via_attic(fleet, why, attic, &dst, &rest).await {
					Ok(()) => Vec::new(),
					Err(e) => {
						warn!("falling back to a direct copy: {e:#}");
						rest
					}
				},
				None => rest,
			},
			Step::DstSubstitutes => {
				let fetched = try_in_span(
					work_span!(
						"substituting",
						what = why,
						on = dst.name(),
						paths = rest.len()
					),
					valid_on(fleet, &dst, &rest, true),
				)
				.await;
				match fetched {
					Ok(fetched) => without(rest, &fetched),
					Err(e) if matches!(dst, Dst::Local) => return Err(e),
					Err(e) => {
						warn!(
							"{} could not substitute {why}, falling back to a copy: {e:#}",
							dst.name()
						);
						let present = valid_on(fleet, &dst, &rest, false).await?;
						without(rest, &present)
					}
				}
			}
			Step::FromLocal => {
				if matches!(dst, Dst::Local) {
					rest
				} else {
					let held = valid_on(fleet, &Dst::Local, &rest, false).await?;
					if !held.is_empty() {
						let paths: Vec<StorePath> =
							rest.iter().filter(|p| held.contains(*p)).cloned().collect();
						copy(fleet, why, Site::Local, &dst, &paths).await?;
					}
					without(rest, &held)
				}
			}
			Step::FromTarget => match target {
				Some(target) => {
					let held = target.held(&rest);
					if !held.is_empty() {
						copy_from(fleet, why, target.name, target.store, &dst, &held).await?;
					}
					without(rest, &held.into_iter().collect())
				}
				None => rest,
			},
			Step::LocalRelay => {
				// Nothing built these and the destination could not substitute them, but "no substituter has it"
				// was decided against the destination's substituters, not ours. A derivation skipped because our
				// store called it substitutable lands here, so before giving up, try to pull it in and relay.
				let orphans: Vec<StorePath> = rest
					.iter()
					.filter(|path| fleet.knowledge.producer(path, dst.exclude()).is_none())
					.cloned()
					.collect();
				if orphans.is_empty() {
					rest
				} else {
					let fetched = try_in_span(
						work_span!(
							"substituting for relay",
							what = why,
							on = "local",
							paths = orphans.len()
						),
						valid_on(fleet, &Dst::Local, &orphans, true),
					)
					.await?;
					if fetched.len() != orphans.len() {
						let missing = orphans
							.iter()
							.find(|path| !fetched.contains(*path))
							.expect("a path is missing");
						bail!(
							"{missing} is needed on {} but is not in the local store, not on any builder, \
							 and no substituter has it",
							dst.name()
						);
					}
					copy(fleet, why, Site::Local, &dst, &orphans).await?;
					without(rest, &fetched)
				}
			}
			Step::FromProducers => {
				let (mine, elsewhere) = fleet.knowledge.by_producer(&rest, dst.exclude());
				for (id, paths) in mine {
					copy(fleet, why, Site::Builder(id), &dst, &paths).await?;
				}
				elsewhere
			}
		};
	}

	if !rest.is_empty() {
		match policy.leftover {
			Leftover::Fatal => {
				let missing = &rest[0];
				match dst {
					Dst::Local => {
						bail!("{missing} was neither built nor available from any substituter")
					}
					_ => bail!(
						"{missing} is needed on {} but is not in the local store, not on any builder, \
						 and no substituter has it",
						dst.name()
					),
				}
			}
			Leftover::Debug => debug!(
				"{} results are not in the cache and were not built here; the target has to \
				 substitute them from wherever we did",
				rest.len()
			),
		}
	}

	if let Some(site) = dst.site()
		&& site.is_daemon()
	{
		fleet.knowledge.learn_present(site, paths);
	}
	Ok(())
}

fn without(rest: Vec<StorePath>, gone: &HashSet<StorePath>) -> Vec<StorePath> {
	rest.into_iter()
		.filter(|path| !gone.contains(path))
		.collect()
}

async fn valid_on(
	fleet: &Fleet,
	dst: &Dst<'_>,
	paths: &[StorePath],
	substitute: bool,
) -> Result<HashSet<StorePath>> {
	if paths.is_empty() {
		return Ok(HashSet::new());
	}
	let name = dst.name();
	let valid = match dst {
		Dst::Local => {
			let mut conn = StoreReadFactory::open(&fleet.local)
				.await
				.context("connecting to the local nix daemon")?;
			conn.query_valid_paths(paths, substitute).await
		}
		Dst::Builder { builder, .. } => {
			let mut conn = builder.take_conn().await?;
			let valid = conn.query_valid_paths(paths, substitute).await;
			if valid.is_ok() {
				builder.put_conn(conn).await;
			}
			valid
		}
		Dst::Foreign { store, .. } => {
			let mut conn = StoreReadFactory::open(*store)
				.await
				.with_context(|| format!("connecting to the store of {name}"))?;
			// Same reason as everywhere else: we are about to push and then ask this store to fetch, and its
			// hour long memory of the cache not having the path predates the push.
			if let Err(e) = conn.set_options_with(&[NEGATIVE_TTL]).await {
				debug!("{name} kept its negative cache: {e}");
			}
			conn.query_valid_paths(paths, substitute).await
		}
		Dst::Attic => {
			let attic = fleet
				.attic
				.as_ref()
				.ok_or_else(|| anyhow!("no cache is configured"))?;
			let mut writer = StoreWriteFactory::open(attic)
				.await
				.context("connecting to attic")?;
			writer.query_valid(paths).await
		}
	};
	valid
		.with_context(|| format!("asking {name} which paths it has"))
		.map(|valid| valid.into_iter().collect())
}

/// Pulls the paths a cache confirmed holding straight onto the target and returns what is still
/// missing. Probe and copy failures degrade to "the cache had nothing": these paths all have another
/// way to arrive, so a broken cache costs a warning, not the build.
async fn from_cache<S: StoreReadFactory + Budgeted>(
	fleet: &Fleet,
	why: &str,
	src: Site,
	cache: &S,
	hits: Vec<StorePath>,
	dst: &Dst<'_>,
	rest: Vec<StorePath>,
) -> Vec<StorePath> {
	if hits.is_empty() {
		return rest;
	}
	let fetched = match dst.sink(fleet) {
		Ok(Sink::Store(store)) => {
			reporting(
				why,
				&site_name(fleet, src),
				dst.name(),
				cache,
				store,
				&hits,
				fleet.opts.copy_jobs,
			)
			.await
		}
		Ok(Sink::Attic(_)) => Err(anyhow!("a cache is never copied into the cache")),
		Err(e) => Err(e),
	};
	match fetched {
		Ok(()) => {
			let hits: HashSet<StorePath> = hits.into_iter().collect();
			without(rest, &hits)
		}
		Err(e) => {
			warn!(
				"falling back for {} paths from {}: {e:#}",
				hits.len(),
				site_name(fleet, src)
			);
			rest
		}
	}
}

async fn via_attic(
	fleet: &Fleet,
	why: &str,
	attic: &AtticCache,
	dst: &Dst<'_>,
	paths: &[StorePath],
) -> Result<()> {
	let (mine, elsewhere) = fleet.knowledge.by_producer(paths, dst.exclude());
	push_from_holders(fleet, why, &mine).await?;
	if !matches!(dst, Dst::Local) && !elsewhere.is_empty() {
		let held = valid_on(fleet, &Dst::Local, &elsewhere, false).await?;
		if !held.is_empty() {
			let held: Vec<StorePath> = elsewhere.into_iter().filter(|p| held.contains(p)).collect();
			copy(fleet, why, Site::Local, &Dst::Attic, &held).await?;
		}
	}
	let Sink::Store(store) = dst.sink(fleet)? else {
		bail!("the cache cannot be its own transport");
	};
	reporting(
		why,
		&site_name(fleet, Site::Attic),
		dst.name(),
		attic,
		store,
		paths,
		fleet.opts.copy_jobs,
	)
	.await
	.with_context(|| format!("fetching {why} from the cache"))
}

async fn push_from_holders(
	fleet: &Fleet,
	why: &str,
	mine: &HashMap<BuilderId, Vec<StorePath>>,
) -> Result<()> {
	// Nothing to push is not the same as a successful push: no builder holds these, so the fetch that
	// follows is asking the cache for something this run never put there.
	if mine.is_empty() {
		debug!("nothing to upload; no builder holds any of these paths");
	}
	for (id, paths) in mine {
		copy(fleet, why, Site::Builder(*id), &Dst::Attic, paths).await?;
	}
	Ok(())
}

fn site_name(fleet: &Fleet, site: Site) -> String {
	match site {
		Site::Local => "local".to_owned(),
		Site::Builder(id) => fleet.builders.name(id),
		Site::Attic => "attic".to_owned(),
		Site::Substituter(index) => fleet.substituters[index].endpoint().to_owned(),
	}
}

pub(crate) async fn copy_from(
	fleet: &Fleet,
	why: &str,
	src_name: &str,
	src: &BuilderStore,
	dst: &Dst<'_>,
	paths: &[StorePath],
) -> Result<()> {
	let what = format!("{why}: {src_name} -> {}", dst.name());
	let jobs = fleet.opts.copy_jobs;
	let copied = match dst.sink(fleet)? {
		Sink::Store(store) => reporting(why, src_name, dst.name(), src, store, paths, jobs).await,
		Sink::Attic(attic) => reporting(why, src_name, dst.name(), src, attic, paths, jobs).await,
	};
	copied.with_context(|| format!("copying {what}"))
}

pub(crate) async fn copy(
	fleet: &Fleet,
	why: &str,
	src: Site,
	dst: &Dst<'_>,
	paths: &[StorePath],
) -> Result<()> {
	let from = site_name(fleet, src);
	let jobs = fleet.opts.copy_jobs;
	let copied = match (src, dst.sink(fleet)?) {
		(Site::Local, _) => return copy_from(fleet, why, "local", &fleet.local, dst, paths).await,
		(Site::Builder(id), _) => {
			let builder = fleet.builder(id)?;
			return copy_from(fleet, why, &builder.name, builder.store(), dst, paths).await;
		}
		(Site::Attic, Sink::Store(store)) => match fleet.attic.as_ref() {
			Some(attic) => reporting(why, &from, dst.name(), attic, store, paths, jobs).await,
			None => bail!("no cache is configured"),
		},
		(Site::Substituter(index), Sink::Store(store)) => {
			reporting(
				why,
				&from,
				dst.name(),
				&fleet.substituters[index],
				store,
				paths,
				jobs,
			)
			.await
		}
		(Site::Attic | Site::Substituter(_), Sink::Attic(_)) => {
			bail!("a cache is never copied into the cache")
		}
	};
	copied.with_context(|| format!("copying {why}: {from} -> {}", dst.name()))
}
