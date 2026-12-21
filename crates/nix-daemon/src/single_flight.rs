use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;

use tokio::sync::watch;

pub struct SingleFlight<K, V> {
	slots: Mutex<HashMap<K, watch::Sender<State<V>>>>,
}

impl<K, V> Default for SingleFlight<K, V> {
	fn default() -> Self {
		Self {
			slots: Mutex::new(HashMap::new()),
		}
	}
}

impl<K, V> std::fmt::Debug for SingleFlight<K, V> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let slots = self.slots.lock().expect("poison");
		f.debug_struct("SingleFlight")
			.field("slots", &slots.len())
			.finish()
	}
}

#[derive(Clone)]
enum State<V> {
	InFlight,
	Done(V),
	Failed,
}

pub enum Flight<V> {
	Won(FlightGuard<V>),
	Wait(FlightWaiter<V>),
	Done(V),
}

pub struct FlightWaiter<V>(watch::Receiver<State<V>>);

impl<V: Clone> FlightWaiter<V> {
	pub async fn settled(mut self) -> Option<V> {
		match self
			.0
			.wait_for(|state| !matches!(state, State::InFlight))
			.await
		{
			Ok(state) => match &*state {
				State::Done(value) => Some(value.clone()),
				State::InFlight | State::Failed => None,
			},
			Err(_) => None,
		}
	}
}

pub struct FlightGuard<V> {
	tx: watch::Sender<State<V>>,
	settled: bool,
}

impl<V> FlightGuard<V> {
	pub fn complete(mut self, value: V) {
		self.settled = true;
		self.tx.send_replace(State::Done(value));
	}
}

impl<V> Drop for FlightGuard<V> {
	fn drop(&mut self) {
		if !self.settled {
			self.tx.send_if_modified(|state| {
				if matches!(state, State::InFlight) {
					*state = State::Failed;
					true
				} else {
					false
				}
			});
		}
	}
}

impl<K: Eq + Hash, V: Clone> SingleFlight<K, V> {
	pub fn claim<Q>(&self, key: &Q) -> Flight<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ToOwned<Owned = K> + ?Sized,
	{
		let mut slots = self.slots.lock().expect("poison");
		match slots.get(key) {
			Some(entry) => {
				let state = entry.borrow().clone();
				match state {
					State::Done(value) => Flight::Done(value),
					State::InFlight => Flight::Wait(FlightWaiter(entry.subscribe())),
					State::Failed => {
						entry.send_replace(State::InFlight);
						Flight::Won(FlightGuard {
							tx: entry.clone(),
							settled: false,
						})
					}
				}
			}
			None => {
				let (tx, _) = watch::channel(State::InFlight);
				slots.insert(key.to_owned(), tx.clone());
				Flight::Won(FlightGuard { tx, settled: false })
			}
		}
	}

	pub fn get<Q>(&self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let slots = self.slots.lock().expect("poison");
		match slots.get(key).map(|entry| entry.borrow().clone()) {
			Some(State::Done(value)) => Some(value),
			_ => None,
		}
	}

	pub fn held<Q>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let slots = self.slots.lock().expect("poison");
		match slots.get(key) {
			Some(entry) => !matches!(&*entry.borrow(), State::Failed),
			None => false,
		}
	}

	pub fn insert(&self, key: K, value: V) {
		let mut slots = self.slots.lock().expect("poison");
		match slots.get(&key) {
			Some(entry) => {
				entry.send_replace(State::Done(value));
			}
			None => {
				let (tx, _) = watch::channel(State::Done(value));
				slots.insert(key, tx);
			}
		}
	}

	pub fn retain(&self, mut keep: impl FnMut(&K, Option<&V>) -> bool) -> usize {
		let mut slots = self.slots.lock().expect("poison");
		let before = slots.len();
		slots.retain(|key, entry| match &*watch::Sender::borrow(entry) {
			State::InFlight => true,
			State::Done(value) => keep(key, Some(value)),
			State::Failed => keep(key, None),
		});
		before - slots.len()
	}

	pub fn len(&self) -> usize {
		self.slots.lock().expect("poison").len()
	}

	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	pub fn with<Q, R>(&self, f: impl FnOnce(&dyn Fn(&Q) -> Option<V>) -> R) -> R
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let slots = self.slots.lock().expect("poison");
		let look = |key: &Q| match slots.get(key).map(|entry| entry.borrow().clone()) {
			Some(State::Done(value)) => Some(value),
			_ => None,
		};
		f(&look)
	}
}

#[cfg(test)]
mod tests {
	use super::{Flight, SingleFlight};

	#[tokio::test]
	async fn second_claimant_waits_for_the_first() {
		let flights: SingleFlight<String, u32> = SingleFlight::default();
		let Flight::Won(guard) = flights.claim("a") else {
			panic!("first claim wins");
		};
		let Flight::Wait(waiter) = flights.claim("a") else {
			panic!("second claim waits");
		};
		assert!(flights.held("a"));
		assert_eq!(flights.get("a"), None);
		guard.complete(7);
		assert_eq!(waiter.settled().await, Some(7));
		assert_eq!(flights.get("a"), Some(7));
		assert!(matches!(flights.claim("a"), Flight::Done(7)));
	}

	#[tokio::test]
	async fn dropped_guard_hands_the_key_to_a_waiter() {
		let flights: SingleFlight<String, u32> = SingleFlight::default();
		let Flight::Won(guard) = flights.claim("a") else {
			panic!("first claim wins");
		};
		let Flight::Wait(waiter) = flights.claim("a") else {
			panic!("second claim waits");
		};
		drop(guard);
		assert_eq!(waiter.settled().await, None);
		assert!(!flights.held("a"));
		assert!(matches!(flights.claim("a"), Flight::Won(_)));
	}

	#[tokio::test]
	async fn retain_never_drops_a_flight_in_progress() {
		let flights: SingleFlight<String, u32> = SingleFlight::default();
		flights.insert("done".to_owned(), 1);
		let Flight::Won(failed) = flights.claim("failed") else {
			panic!("first claim wins");
		};
		drop(failed);
		let Flight::Won(_running) = flights.claim("running") else {
			panic!("first claim wins");
		};
		assert_eq!(flights.retain(|_, _| false), 2);
		assert_eq!(flights.len(), 1);
		assert!(flights.held("running"));
		assert!(matches!(flights.claim("done"), Flight::Won(_)));
	}

	#[tokio::test]
	async fn inserted_facts_wake_waiters() {
		let flights: SingleFlight<String, u32> = SingleFlight::default();
		let Flight::Won(_guard) = flights.claim("a") else {
			panic!("first claim wins");
		};
		let Flight::Wait(waiter) = flights.claim("a") else {
			panic!("second claim waits");
		};
		flights.insert("a".to_owned(), 3);
		assert_eq!(waiter.settled().await, Some(3));
		assert_eq!(flights.with(|look| look("a")), Some(3));
	}
}
