//! `child_id` keeps the series of every leaf of a nested composition apart.

use std::collections::HashSet;

use metriken_storage::types::child_id;

/// A composition of three children holding one, four and two leaves, each
/// leaf of its own (id 0): every leaf gets its own id, where its inner
/// child's id or its index in that child alone would repeat one.
#[test]
fn each_leaf_of_an_uneven_two_level_tree_has_its_own_id() {
    let sizes = [1, 4, 2];
    let mut ids = HashSet::new();
    let mut leaves = 0;
    for (i, &n) in sizes.iter().enumerate() {
        for j in 0..n {
            let id = child_id(child_id(0, j, n), i, sizes.len());
            assert!(ids.insert(id), "leaf {j} of child {i} repeats id {id}");
            leaves += 1;
        }
    }
    assert_eq!(leaves, 7);
}
