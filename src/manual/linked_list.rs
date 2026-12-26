use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

const OSC: Ordering = Ordering::SeqCst;

#[derive(Debug)]
pub(super) struct Node<K, V> {
    key: Option<K>,
    pub val: AtomicPtr<V>,
    next: AtomicPtr<Node<K, V>>,
}

impl<K, V> Node<K, V> {
    fn empty() -> Self {
        Node {
            key: None,
            val: AtomicPtr::new(ptr::null_mut()),
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn new(key: K, val: V) -> Self {
        let v = Box::new(val);
        Node {
            key: Some(key),
            val: AtomicPtr::new(Box::into_raw(v)),
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

// impl<K, V> Drop for Node<K, V> {
//     fn drop(&mut self) {
//         unsafe {
//             drop(Box::from_raw(self.val.load(OSC)));
//         }
//     }
// }

#[derive(Debug)]
pub(super) struct LinkedList<K, V> {
    head: AtomicPtr<Node<K, V>>,
    tail: AtomicPtr<Node<K, V>>,
}

impl<K, V> Default for LinkedList<K, V> {
    fn default() -> Self {
        let head = Box::new(Node::empty());
        let tail = Box::into_raw(Box::new(Node::empty()));
        head.next.store(tail, OSC);

        LinkedList {
            head: AtomicPtr::new(Box::into_raw(head)),
            tail: AtomicPtr::new(tail),
        }
    }
}

impl<K, V> LinkedList<K, V>
where
    K: Ord,
    V: Copy,
{
    pub(super) fn insert(
        &self,
        key: K,
        val: V,
        remove_nodes: &mut Vec<*mut Node<K, V>>,
    ) -> Option<*mut V> {
        let mut key_opt = Some(key);
        let mut new_node: Option<Box<Node<K, V>>> = None;
        let mut left_node = ptr::null_mut();
        let tail = self.tail.load(Ordering::Relaxed);

        loop {
            let right_node = {
                let search_key = match new_node {
                    Some(ref n) => n.key.as_ref().unwrap(),
                    None => key_opt.as_ref().unwrap(),
                };
                self.search(search_key, &mut left_node, remove_nodes)
            };

            let key_matches = right_node != tail && {
                let search_key = match new_node {
                    Some(ref n) => n.key.as_ref().unwrap(),
                    None => key_opt.as_ref().unwrap(),
                };
                unsafe { &*right_node }
                    .key
                    .as_ref()
                    .map(|k| k == search_key)
                    .unwrap_or(false)
            };

            if key_matches {
                let rn = unsafe { &*right_node };
                let v = Box::new(val);
                let old = rn.val.swap(Box::into_raw(v), OSC);
                if let Some(node) = new_node {
                    remove_nodes.push(Box::into_raw(node));
                }
                return Some(old);
            }

            let node = match new_node.take() {
                Some(n) => n,
                None => Box::new(Node::new(key_opt.take().unwrap(), val)),
            };
            node.next.store(right_node, OSC);

            let new_node_ptr = Box::into_raw(node);
            if unsafe { &*left_node }
                .next
                .compare_and_swap(right_node, new_node_ptr, OSC)
                == right_node
            {
                return None;
            }
            new_node = Some(unsafe { Box::from_raw(new_node_ptr) });
        }
    }

    // Wait-free read traversal. Acquire loads are reclamation-safe because
    // MapHandle::enter_epoch publishes the odd epoch and executes a SeqCst
    // fence before calling get(), pairing with the SeqCst fence before handle
    // epoch loads in MapHandle::cleanup().
    pub(super) fn get(
        &self,
        search_key: &K,
        _remove_nodes: &mut Vec<*mut Node<K, V>>,
    ) -> Option<V> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let mut curr = Self::get_unmarked_reference(unsafe { &*head }.next.load(Ordering::Acquire));

        while curr != tail {
            let node = unsafe { &*curr };
            let next = node.next.load(Ordering::Acquire);
            if !Self::is_marked_reference(next) {
                if let Some(ref k) = node.key {
                    match k.cmp(search_key) {
                        ::std::cmp::Ordering::Less => {}
                        ::std::cmp::Ordering::Equal => {
                            return Some(unsafe { *node.val.load(Ordering::Acquire) });
                        }
                        ::std::cmp::Ordering::Greater => return None,
                    }
                }
            }
            curr = Self::get_unmarked_reference(next);
        }

        None
    }

    pub(super) fn delete(
        &self,
        search_key: &K,
        remove_nodes: &mut Vec<*mut Node<K, V>>,
    ) -> Option<V> {
        let mut left_node = ptr::null_mut();
        let mut right_node;
        let mut right_node_next;

        loop {
            right_node = self.search(search_key, &mut left_node, remove_nodes);
            if (right_node == self.tail.load(OSC))
                || unsafe { &*right_node }
                    .key
                    .as_ref()
                    .map(|k| k != search_key)
                    .unwrap_or(true)
            {
                return None; //failed delete
            }
            right_node_next = unsafe { &*right_node }.next.load(OSC);
            if !Self::is_marked_reference(right_node_next)
                && unsafe { &*right_node }.next.compare_and_swap(
                    right_node_next,
                    Self::get_marked_reference(right_node_next),
                    OSC,
                ) == right_node_next
            {
                break;
            }
        }

        //get value to return
        let rn = unsafe { &*right_node };
        let old = unsafe { *rn.val.load(OSC) };

        if unsafe { &*left_node }
            .next
            .compare_and_swap(right_node, right_node_next, OSC)
            != right_node
        {
            let _ = self.search(
                unsafe { &*right_node }.key.as_ref().unwrap(),
                &mut left_node,
                remove_nodes,
            );
        } else {
            remove_nodes.push(right_node);
        }

        Some(old) //successful delete
    }

    fn is_marked_reference(ptr: *mut Node<K, V>) -> bool {
        (ptr as usize & 0x1) == 1
    }
    fn get_marked_reference(ptr: *mut Node<K, V>) -> *mut Node<K, V> {
        (ptr as usize | 0x1) as *mut _
    }
    fn get_unmarked_reference(ptr: *mut Node<K, V>) -> *mut Node<K, V> {
        (ptr as usize & !0x1) as *mut _
    }

    fn search(
        &self,
        search_key: &K,
        left_node: &mut *mut Node<K, V>,
        remove_nodes: &mut Vec<*mut Node<K, V>>,
    ) -> *mut Node<K, V> {
        let mut left_node_next = ptr::null_mut();
        let mut right_node;

        //search
        'search_again: loop {
            let mut t = self.head.load(OSC);
            let mut t_next = unsafe { &*t }.next.load(OSC);

            /* 1: Find left_node and right_node */
            loop {
                if !Self::is_marked_reference(t_next) {
                    *left_node = t;
                    left_node_next = t_next;
                }
                t = Self::get_unmarked_reference(t_next);
                if t == self.tail.load(OSC) {
                    break;
                }
                t_next = unsafe { &*t }.next.load(OSC);
                if !Self::is_marked_reference(t_next)
                    && unsafe { &*t }
                        .key
                        .as_ref()
                        .map(|k| k >= search_key)
                        .unwrap_or(false)
                {
                    break;
                }
            }
            right_node = t;

            /* 2: Check nodes are adjacent */
            if left_node_next == right_node {
                if right_node != self.tail.load(OSC)
                    && Self::is_marked_reference(unsafe { &*right_node }.next.load(OSC))
                {
                    continue 'search_again;
                } else {
                    return right_node;
                }
            }

            /* 3: Remove one or more marked nodes */
            if unsafe { &**left_node }
                .next
                .compare_and_swap(left_node_next, right_node, OSC)
                == left_node_next
            {
                //drop all of the Nodes that we crossed over,
                //we know nothing inside can be modified so we can just drop all of them with
                //loop until we are at the right_node pointer

                //add to remove_nodes, to be removed
                let mut curr_node = left_node_next; //left_node_next is to be deleted, the ones after it are
                                                    // println!("start curr_node: {:?}", curr_node);

                loop {
                    //start with left_node_next, then go to on until the right_node, but do use that one
                    assert_eq!(Self::is_marked_reference(curr_node), false);
                    remove_nodes.push(curr_node);
                    curr_node = unsafe { &*curr_node }.next.load(OSC);
                    assert_eq!(Self::is_marked_reference(curr_node), true);
                    curr_node = Self::get_unmarked_reference(curr_node); //we need unmarked to deref and comp to right_node
                                                                         // println!("curr_node: {:?}", curr_node);
                    if curr_node == right_node {
                        break;
                    }
                }

                if right_node != self.tail.load(OSC)
                    && Self::is_marked_reference(unsafe { &*right_node }.next.load(OSC))
                {
                    continue 'search_again;
                } else {
                    return right_node;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linkedlist_basics() {
        let mut remove_nodes = Vec::new();

        let new_linked_list = LinkedList::default();

        println!("{:?}", new_linked_list);
        new_linked_list.insert(3, 2, &mut remove_nodes);
        new_linked_list.insert(3, 4, &mut remove_nodes);
        new_linked_list.insert(5, 8, &mut remove_nodes);
        new_linked_list.insert(4, 6, &mut remove_nodes);
        new_linked_list.insert(1, 8, &mut remove_nodes);
        new_linked_list.insert(6, 6, &mut remove_nodes);
        //new_linked_list.print();

        assert_eq!(new_linked_list.get(&3, &mut remove_nodes).unwrap(), 4);
        assert_eq!(new_linked_list.get(&5, &mut remove_nodes).unwrap(), 8);
        assert_eq!(new_linked_list.get(&2, &mut remove_nodes), None);
    }

    #[test]
    fn more_linked_list_tests() {
        let mut remove_nodes = Vec::new();

        let new_linked_list = LinkedList::default();
        println!(
            "Insert: {:?}",
            new_linked_list.insert(5, 3, &mut remove_nodes)
        );
        println!(
            "Insert: {:?}",
            new_linked_list.insert(5, 8, &mut remove_nodes)
        );
        println!(
            "Insert: {:?}",
            new_linked_list.insert(2, 3, &mut remove_nodes)
        );

        println!("Get: {:?}", new_linked_list.get(&5, &mut remove_nodes));

        // println!("{:?}", new_linked_list.head.load(OSC));
        // new_linked_list.print();

        new_linked_list.delete(&5, &mut remove_nodes);

        // new_linked_list.print();
    }
}
