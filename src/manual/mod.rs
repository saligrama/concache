//! A concurrent hash map implementation with a hand-written epoch-based memory management scheme.
//!
//! This implementation provides a lock-free hash map using buckets that hold [lock-free linked
//! lists](https://www.microsoft.com/en-us/research/wp-content/uploads/2001/10/2001-disc.pdf).
//! Memory is safely destructed and reclaimed using a simplified variant of _Quiescent-State-Based
//! Reclamation_. Table resizing is not yet supported, but the map will also never fill due to the
//! linked implementation; instead, performance will decrease as the map is filled with more keys.
//!
//! The interface to this map is somewhat different from `HashMap` to support concurrent operation.
//! When you create a new [`Map`],you are given a [`MapHandle`], which allows access to the map's
//! data. To read or mutate the map for elsewhere, you call [`MapHandle::clone`], which gives you
//! a new `MapHandle` that provides concurrent access to the same map.
//!
//! Similarly to [`crossbeam::epoch`](https://docs.rs/crossbeam-epoch/), this `Map` does not
//! guarantee that destructors are called. In practice though, as long as threads do not leak
//! `MapHandle`s, destructors will all eventually be called.
//!
//! Note that unlike `HashMap`, this `Map` requires its values to be `Copy`. This greatly
//! simplifies the map's interface; accesses to the map's data have to be carefully guarded, and
//! there is no simple way to expose references into the map through a method call. Later, we may
//! provide temporary access through closures, similar to `evmap`'s
//! [`ReadHandle::get_and`](https://docs.rs/evmap/4/evmap/struct.ReadHandle.html#method.get_and),
//! but for the time being, values have to be `Copy`.

use std::collections::hash_map::DefaultHasher;
use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{fence, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;

mod linked_list;
use self::linked_list::{LinkedList, Node};

const OSC: Ordering = Ordering::SeqCst;
const REFRESH_RATE: usize = 1000;

struct Table<K, V> {
    nbuckets: usize,
    bmask: usize,
    map: Vec<LinkedList<K, V>>,
    nitems: AtomicUsize,
}

impl<K, V> Table<K, V> {
    fn new(num_of_buckets: usize) -> Self {
        let bmask = if num_of_buckets.is_power_of_two() {
            num_of_buckets - 1
        } else {
            usize::MAX
        };
        let mut t = Table {
            nbuckets: num_of_buckets,
            bmask,
            map: Vec::with_capacity(num_of_buckets),
            nitems: AtomicUsize::new(0),
        };

        for _ in 0..num_of_buckets {
            t.map.push(LinkedList::default());
        }

        t
    }

    #[inline(always)]
    fn bucket_index(&self, hash: usize) -> usize {
        if self.bmask != usize::MAX {
            hash & self.bmask
        } else {
            hash % self.nbuckets
        }
    }
}

impl<K, V> Table<K, V>
where
    K: Hash + Ord,
    V: Copy + Debug,
{
    fn insert(&self, key: K, value: V, remove_nodes: &mut Vec<*mut Node<K, V>>) -> Option<*mut V> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let hash: usize = hasher.finish() as usize;
        let index = self.bucket_index(hash);

        let ret = self.map[index].insert(key, value, remove_nodes);

        if ret.is_none() {
            self.nitems.fetch_add(1, OSC);
        }

        ret
    }

    fn get(&self, key: &K, remove_nodes: &mut Vec<*mut Node<K, V>>) -> Option<V> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let hash: usize = hasher.finish() as usize;
        let index = self.bucket_index(hash);

        self.map[index].get(key, remove_nodes)
    }

    fn delete(&self, key: &K, remove_nodes: &mut Vec<*mut Node<K, V>>) -> Option<V> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let hash: usize = hasher.finish() as usize;
        let index = self.bucket_index(hash);

        let ret = self.map[index].delete(key, remove_nodes);

        if ret.is_some() {
            self.nitems.fetch_sub(1, OSC);
        }

        ret
    }
}

/// A handle to a shared [`Map`].
///
/// Any operation performed on this handle affects the map seen by all other related `MapHandle`
/// instances. To get another handle to the `Map`, simply clone any of its handles.
pub struct MapHandle<K, V> {
    map: Arc<Map<K, V>>,
    epoch_counter: Arc<AtomicUsize>,
    local_epoch: usize,
    remove_nodes: Vec<*mut Node<K, V>>,
    remove_val: Vec<*mut V>,
    started_epochs: Vec<usize>,
    refresh: usize,
}

unsafe impl<K, V> Send for MapHandle<K, V>
where
    K: Send + Sync,
    V: Send + Debug,
{
}

impl<K, V> MapHandle<K, V>
where
    V: Debug,
{
    #[inline(always)]
    fn enter_epoch(&mut self) {
        let next = self.local_epoch.wrapping_add(1);
        self.local_epoch = next;
        // Release ensures that if cleanup() observes this odd epoch (after
        // missing our prior even exit), all reads from earlier epochs
        // happen-before reclamation.
        self.epoch_counter.store(next, Ordering::Release);
        // SeqCst fence pairs with the SeqCst fence in cleanup() so either
        // cleanup() observes this odd epoch or subsequent Acquire loads in
        // LinkedList observe every unlink/swap retired before cleanup().
        fence(OSC);
    }

    #[inline(always)]
    fn exit_epoch(&mut self) {
        let next = self.local_epoch.wrapping_add(1);
        self.local_epoch = next;
        // Release ensures all reads of nodes and values in this epoch
        // happen-before any reclaimer observes this even epoch (or a later
        // Release store) and frees them.
        self.epoch_counter.store(next, Ordering::Release);
    }

    fn cleanup(&mut self) {
        if self.remove_nodes.is_empty() && self.remove_val.is_empty() {
            return;
        }

        //epoch set up, load all of the values
        self.started_epochs.clear();
        let handles_map = self.map.handles.read().unwrap();
        // Pair with enter_epoch()'s SeqCst fence so every prior unlink and
        // value swap is ordered before the handle epoch loads below.
        fence(OSC);
        self.started_epochs.reserve(handles_map.len());
        for h in handles_map.iter() {
            self.started_epochs.push(h.load(Ordering::Acquire));
        }
        for (i, h) in handles_map.iter().enumerate() {
            let started_i = self.started_epochs[i];
            if started_i & 1 == 0 {
                continue;
            }
            let mut check = h.load(Ordering::Acquire);
            let mut iter = 0;
            while (check <= started_i) && (check & 1 == 1) {
                if iter & 3 == 0 {
                    // we may be waiting for a thread that isn't currently running
                    thread::yield_now();
                }
                check = h.load(Ordering::Acquire);
                iter += 1;
                //do nothing, epoch spinning
            }
        }
        drop(handles_map);

        //physical deletion, epoch has rolled over so we are safe to proceed with physical deletion
        //epoch rolled over, so we know we have exclusive access to the node

        // println!("{:?}", &self.remove_nodes.len());
        for to_drop in &self.remove_nodes {
            let n = unsafe { (&**to_drop).val.load(OSC) };
            self.remove_val.push(n);
            //[drop the value inside of the node, or add to remove_val]
            drop(unsafe { Box::from_raw(*to_drop) });
        }

        for to_drop in &self.remove_val {
            drop(unsafe { Box::from_raw(*to_drop) });
        }

        //reset (retain heap capacity across cleanups)
        self.remove_nodes.clear();
        self.remove_val.clear();
    }
}

impl<K, V> MapHandle<K, V>
where
    K: Hash + Ord,
    V: Copy + Debug,
{
    /// Inserts a key-value pair into the map.
    ///
    /// If the map did not have this key present, `None` is returned.
    ///
    /// If the map did have this key present, the value is updated, and the old value is returned.
    /// The key is not updated, though; this matters for types that can be `==` without being
    /// identical.
    ///
    /// # Examples
    ///
    /// ```
    /// use concache::manual::Map;
    ///
    /// let mut map = Map::with_capacity(16);
    /// assert_eq!(map.insert(37, "a"), None);
    /// assert_eq!(map.is_empty(), false);
    ///
    /// map.insert(37, "b");
    /// assert_eq!(map.insert(37, "c"), Some("b"));
    /// assert_eq!(map.get(&37), Some("c"));
    /// ```
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.refresh = self.refresh + 1;

        self.enter_epoch();
        let val = self.map.table.insert(key, value, &mut self.remove_nodes);
        self.exit_epoch();

        let mut ret = None;

        if let Some(v) = val {
            ret = Some(unsafe { *v });
            // drop(unsafe { Box::from_raw(v) });
            self.remove_val.push(v);
        }

        if self.refresh == REFRESH_RATE {
            self.refresh = 0;
            self.cleanup();
        }

        ret
    }

    /// Returns a reference to the value corresponding to the key.
    ///
    /// # Examples
    ///
    /// ```
    /// use concache::manual::Map;
    ///
    /// let mut map = Map::with_capacity(16);
    /// map.insert(1, "a");
    /// assert_eq!(map.get(&1), Some("a"));
    /// assert_eq!(map.get(&2), None);
    /// ```
    pub fn get(&mut self, key: &K) -> Option<V> {
        self.refresh = self.refresh + 1;

        self.enter_epoch();
        let ret = self.map.table.get(key, &mut self.remove_nodes);
        self.exit_epoch();

        if self.refresh == REFRESH_RATE {
            self.refresh = 0;
            self.cleanup();
        }

        ret
    }

    /// Removes a key from the map, returning the value at the key if the key was previously in the
    /// map.
    ///
    /// # Examples
    ///
    /// ```
    /// use concache::manual::Map;
    ///
    /// let mut map = Map::with_capacity(16);
    /// map.insert(1, "a");
    /// assert_eq!(map.remove(&1), Some("a"));
    /// assert_eq!(map.remove(&1), None);
    /// ```
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.refresh = self.refresh + 1;

        self.enter_epoch();
        let ret = self.map.table.delete(key, &mut self.remove_nodes);
        self.exit_epoch();

        if self.refresh == REFRESH_RATE {
            self.refresh = 0;
            self.cleanup();
        }

        ret
    }

    /// Returns the number of elements in the map.
    ///
    /// # Examples
    ///
    /// ```
    /// use concache::manual::Map;
    ///
    /// let mut a = Map::with_capacity(16);
    /// assert_eq!(a.len(), 0);
    /// a.insert(1, "a");
    /// assert_eq!(a.len(), 1);
    /// ```
    pub fn len(&self) -> usize {
        self.map.table.nitems.load(OSC)
    }

    /// Returns true if the map contains no elements.
    ///
    /// # Examples
    ///
    /// ```
    /// use concache::manual::Map;
    ///
    /// let mut a = Map::with_capacity(16);
    /// assert!(a.is_empty());
    /// a.insert(1, "a");
    /// assert!(!a.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.map.table.nitems.load(OSC) == 0
    }
}

impl<K, V> Clone for MapHandle<K, V> {
    fn clone(&self) -> Self {
        let ret = Self {
            map: Arc::clone(&self.map),
            epoch_counter: Arc::new(AtomicUsize::new(0)),
            local_epoch: 0,
            remove_nodes: Vec::new(),
            remove_val: Vec::new(),
            started_epochs: Vec::new(),
            refresh: 0,
        };

        let mut handles_vec = self.map.handles.write().unwrap(); //handles vector
        handles_vec.push(Arc::clone(&ret.epoch_counter));

        ret
    }
}

/// A shared, concurrent hash map.
///
/// See [`MapHandle`] for how to interact with this map.
pub struct Map<K, V> {
    table: Table<K, V>,
    handles: RwLock<Vec<Arc<AtomicUsize>>>, //(started, finished)
}

impl<K, V> Map<K, V> {
    /// Create a new, shared map and return a handle to it.
    ///
    /// The map will have `nbuckets` buckets to distribute stored keys among. If there are many
    /// more keys than buckets, performance will suffer, as all the keys in a key's bucket must be
    /// searched to read or update that key.
    pub fn with_capacity(nbuckets: usize) -> MapHandle<K, V> {
        let new_hashmap = Map {
            table: Table::new(nbuckets),
            handles: RwLock::new(Vec::new()),
        };
        let ret = MapHandle {
            map: Arc::new(new_hashmap),
            epoch_counter: Arc::new(AtomicUsize::new(0)),
            local_epoch: 0,
            remove_nodes: Vec::new(),
            remove_val: Vec::new(),
            started_epochs: Vec::new(),
            refresh: 0,
        };

        //push the first maphandle into the epoch system
        let hashmap = Arc::clone(&ret.map);
        let mut handles_vec = hashmap.handles.write().unwrap();
        handles_vec.push(Arc::clone(&ret.epoch_counter));
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{thread_rng, Rng};
    use std::thread;

    /*
    the data produced is a bit strange because of the way I take mod to test only even values
    are inserted so the end number of values should be n/2 (computer style) and the capacity
    of the map should be equal to the greatest power of 2 less than n/2.
    */
    #[test]
    fn hashmap_concurr() {
        let handle = Map::with_capacity(8); //changed this,
        let mut threads = vec![];
        let nthreads = 10;
        // let handle = MapHandle::new(Arc::clone(&new_hashmap).table.read().unwrap());
        for _ in 0..nthreads {
            let mut new_handle = handle.clone();

            threads.push(thread::spawn(move || {
                let num_iterations = 1000000;
                for _ in 0..num_iterations {
                    let mut rng = thread_rng();
                    let val = rng.gen_range(0, 8);
                    let two = rng.gen_range(0, 3);

                    if two % 3 == 0 {
                        new_handle.insert(val, val);
                    } else if two % 3 == 1 {
                        let v = new_handle.get(&val);
                        if v.is_some() {
                            assert_eq!(v.unwrap(), val);
                        }
                    } else {
                        new_handle.remove(&val);
                    }
                }
                assert_eq!(new_handle.epoch_counter.load(OSC), num_iterations * 2);
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn hashmap_remove() {
        let mut handle = Map::with_capacity(8);
        handle.insert(1, 3);
        handle.insert(2, 5);
        handle.insert(3, 8);
        handle.insert(4, 3);
        handle.insert(5, 4);
        handle.insert(6, 5);
        handle.insert(7, 3);
        handle.insert(8, 3);
        handle.insert(9, 3);
        handle.insert(10, 3);
        handle.insert(11, 3);
        handle.insert(12, 3);
        handle.insert(13, 3);
        handle.insert(14, 3);
        handle.insert(15, 3);
        handle.insert(16, 3);
        assert_eq!(handle.get(&1).unwrap(), 3);
        assert_eq!(handle.remove(&1).unwrap(), 3);
        assert_eq!(handle.get(&1), None);
        assert_eq!(handle.remove(&2).unwrap(), 5);
        assert_eq!(handle.remove(&16).unwrap(), 3);
        assert_eq!(handle.get(&16), None);
    }

    #[test]
    fn hashmap_basics() {
        let mut new_hashmap = Map::with_capacity(8);

        new_hashmap.insert(1, 1);
        new_hashmap.insert(2, 5);
        new_hashmap.insert(12, 5);
        new_hashmap.insert(13, 7);
        new_hashmap.insert(0, 0);

        new_hashmap.insert(20, 3);
        new_hashmap.insert(3, 2);
        new_hashmap.insert(4, 1);

        assert_eq!(new_hashmap.insert(20, 5).unwrap(), 3); //repeated
        assert_eq!(new_hashmap.insert(3, 8).unwrap(), 2); //repeated
        assert_eq!(new_hashmap.insert(5, 5), None);

        let cln = Arc::clone(&new_hashmap.map);
        assert_eq!(cln.table.nitems.load(OSC), 9);

        new_hashmap.insert(3, 8); //repeated

        assert_eq!(new_hashmap.get(&20).unwrap(), 5);
        assert_eq!(new_hashmap.get(&12).unwrap(), 5);
        assert_eq!(new_hashmap.get(&1).unwrap(), 1);
        assert_eq!(new_hashmap.get(&0).unwrap(), 0);
        assert!(new_hashmap.get(&3).unwrap() != 2); // test that it changed

        // try the same assert_eqs
        assert_eq!(new_hashmap.get(&20).unwrap(), 5);
        assert_eq!(new_hashmap.get(&12).unwrap(), 5);
        assert_eq!(new_hashmap.get(&1).unwrap(), 1);
        assert_eq!(new_hashmap.get(&0).unwrap(), 0);
        assert!(new_hashmap.get(&3).unwrap() != 2); // test that it changed
    }

    #[test]
    fn bucket_index_and_reclaim_parity() {
        let capacities = [1usize, 2, 3, 4, 7, 8, 16, 100, 1000, 1024];
        let hashes = [0usize, 1, 7, 8, 999, 1023, 1024, 0xdead_beef, usize::MAX];
        for &cap in &capacities {
            let table: Table<usize, usize> = Table::new(cap);
            for &h in &hashes {
                assert_eq!(table.bucket_index(h), h % cap);
            }
        }

        // Exercise > REFRESH_RATE reads, updates, and removals on pow2 and non-pow2 maps.
        for &cap in &[1usize, 7, 16, 64] {
            let mut map = Map::with_capacity(cap);
            for k in 0..256usize {
                assert_eq!(map.insert(k, k), None);
            }
            for round in 1..=5usize {
                for k in 0..256usize {
                    assert_eq!(map.insert(k, k + round), Some(k + round - 1));
                }
            }
            for _ in 0..5 {
                for k in 0..256usize {
                    assert_eq!(map.get(&k), Some(k + 5));
                }
                assert_eq!(map.get(&9999), None);
            }
            for k in 0..128usize {
                assert_eq!(map.remove(&k), Some(k + 5));
                assert_eq!(map.get(&k), None);
            }
            for k in 128..256usize {
                assert_eq!(map.get(&k), Some(k + 5));
            }
            assert_eq!(map.len(), 128);
        }
    }

    #[test]
    fn concurrent_reclaim_readers_and_mutators() {
        let map = Map::with_capacity(16);
        let mut threads = Vec::new();
        for tid in 0..8usize {
            let mut h = map.clone();
            threads.push(thread::spawn(move || {
                for iter in 0..40_000usize {
                    let k = (iter + tid) & 31;
                    if tid < 4 {
                        if let Some(v) = h.get(&k) {
                            assert_eq!(v & 31, k);
                        }
                    } else if iter & 1 == 0 {
                        let v = (iter << 5) | k;
                        if let Some(old) = h.insert(k, v) {
                            assert_eq!(old & 31, k);
                        }
                    } else if let Some(old) = h.remove(&k) {
                        assert_eq!(old & 31, k);
                    }
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    // /**
    //  * Added Test Case from https://gitlab.nebulanet.cc/xacrimon/rs-hm-bench
    //  */
    // #[test]
    // fn rs_hm_bench() {
    //     const ITER_C: usize = 20000;
    //     const INSV: [u128; 16] = [18, 38, 86182734, 9491, 8471, 98591, 9, 871, 98123, 98391, 9863, 1982, 9386923, 1986, 9824, 1982];
    //     const INSV2: [u128; 16] = [9491, 18, 38, 86182734, 8471, 98591, 9, 871, 98123, 98391, 9863, 1982, 9386923, 1986, 9824, 1982];
    //     let chunk_iter_c = (0..ITER_C).step_by(1250);
    //     let map_h = Map::with_capacity(ITER_C);

    //     for chunk in chunk_iter_c {
    //         let mut map = map_h.clone();
    //         thread::spawn(move || {
    //             let end = chunk + 1250;
    //             for i in chunk..end {
    //                 map.insert(i, INSV);
    //                 map.insert(i, INSV2);
    //             }
    //         });
    //     }
    // }
}
