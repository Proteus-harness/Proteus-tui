pub mod drawing;
pub mod labels;
pub mod layout;
pub mod parser;
pub mod routing;
pub mod types;

// Visit matching and directly nested declarations in source order. A child contributes
// its own nodes before its subtree; repeat IDs share that subtree, not their declarations.
fn member_groups<'a>(groups: &'a [types::Subgraph], id: &'a str) -> impl Iterator<Item = (&'a types::Subgraph, bool)> {
    let mut pending = vec![(id, groups.iter())];
    let mut expanded = std::collections::HashSet::new();
    std::iter::from_fn(move || {
        loop {
            let (parent, groups_left) = pending.last_mut()?;
            let Some(group) = groups_left.next() else {
                pending.pop();
                continue;
            };
            let child = group.parent_id.as_deref() == Some(*parent);
            if !child && group.id != *parent {
                continue;
            }
            if child && expanded.insert(group.id.as_str()) {
                pending.push((group.id.as_str(), groups.iter()));
            }
            return Some((group, child));
        }
    })
}
