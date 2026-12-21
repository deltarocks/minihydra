use std::fmt;
use std::sync::{Arc, RwLock};

use tokio::sync::watch;

use crate::builder::Builder;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BuilderId {
	slot: u32,
	generation: u32,
}

impl BuilderId {
	pub(crate) fn new(slot: usize, generation: u32) -> Self {
		Self {
			slot: u32::try_from(slot).expect("fewer than 2^32 builder slots"),
			generation,
		}
	}

	#[cfg(test)]
	pub(crate) const fn fixed(slot: u32) -> Self {
		Self {
			slot,
			generation: 0,
		}
	}

	pub(crate) fn slot(self) -> usize {
		self.slot as usize
	}

	pub(crate) fn generation(self) -> u32 {
		self.generation
	}
}

impl fmt::Display for BuilderId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}.{}", self.slot, self.generation)
	}
}

#[derive(Debug)]
pub struct BuilderGone(pub BuilderId);

impl fmt::Display for BuilderGone {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "builder {} was removed from the pool", self.0)
	}
}

impl std::error::Error for BuilderGone {}

pub(crate) type Member = (BuilderId, Arc<Builder>);

struct Slot {
	generation: u32,
	builder: Option<Arc<Builder>>,
}

pub(crate) struct Pool {
	slots: RwLock<Vec<Slot>>,
	changed: watch::Sender<u64>,
}

impl Pool {
	pub fn new() -> Self {
		Self {
			slots: RwLock::new(Vec::new()),
			changed: watch::Sender::new(0),
		}
	}

	pub fn add(&self, builder: Arc<Builder>) -> BuilderId {
		let mut slots = self.slots.write().expect("poison");
		let id = match slots.iter().position(|slot| slot.builder.is_none()) {
			Some(index) => {
				slots[index].builder = Some(builder);
				BuilderId::new(index, slots[index].generation)
			}
			None => {
				slots.push(Slot {
					generation: 0,
					builder: Some(builder),
				});
				BuilderId::new(slots.len() - 1, 0)
			}
		};
		drop(slots);
		self.changed.send_modify(|version| *version += 1);
		id
	}

	pub fn remove(&self, id: BuilderId) -> Option<Arc<Builder>> {
		let mut slots = self.slots.write().expect("poison");
		let slot = slots.get_mut(id.slot())?;
		if slot.generation != id.generation() {
			return None;
		}
		let removed = slot.builder.take()?;
		slot.generation += 1;
		drop(slots);
		self.changed.send_modify(|version| *version += 1);
		Some(removed)
	}

	pub fn view(&self) -> Vec<Member> {
		self.slots
			.read()
			.expect("poison")
			.iter()
			.enumerate()
			.filter_map(|(index, slot)| {
				let builder = slot.builder.clone()?;
				Some((BuilderId::new(index, slot.generation), builder))
			})
			.collect()
	}

	pub fn get(&self, id: BuilderId) -> Result<Arc<Builder>, BuilderGone> {
		self.slots
			.read()
			.expect("poison")
			.get(id.slot())
			.filter(|slot| slot.generation == id.generation())
			.and_then(|slot| slot.builder.clone())
			.ok_or(BuilderGone(id))
	}

	pub fn name(&self, id: BuilderId) -> String {
		match self.get(id) {
			Ok(builder) => builder.name.clone(),
			Err(gone) => format!("removed builder {}", gone.0),
		}
	}

	pub fn subscribe(&self) -> watch::Receiver<u64> {
		self.changed.subscribe()
	}
}
