//! Compare local reachability. Neither dates nor a single merge base
//! identify the commits unique to each side of a criss-cross merge.
use super::*;
use std::collections::btree_map::Entry;

struct Graph<'a> {
    store: &'a gix_odb::Handle,
    bytes: &'a mut Budget,
    edges: Budget,
    shallow: HashSet<ObjectId>,
    parents: BTreeMap<ObjectId, Vec<ObjectId>>,
    scratch: Vec<u8>,
}

fn parents(
    tip: &Tip<'_>,
    shallow: &HashSet<ObjectId>,
    edges: &mut Budget,
) -> io::Result<Vec<ObjectId>> {
    if shallow.contains(&tip.id) {
        return Ok(Vec::new());
    }
    edges.consume(tip.commit.parents.len())?;
    Ok(tip.commit.parents().collect())
}

impl Graph<'_> {
    fn get(&mut self, id: ObjectId) -> io::Result<&[ObjectId]> {
        Ok(match self.parents.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let tip = verified_commit(self.store, id, self.bytes, &mut self.scratch)?;
                entry.insert(parents(&tip, &self.shallow, &mut self.edges)?)
            }
        })
    }

    // Most checkouts differ by only a few commits. Stop each side at
    // its first merge, root or shallow boundary. If these prefixes meet,
    // every path to an older commit must pass through the intersection.
    fn linear(&mut self, local: ObjectId, remote: ObjectId) -> io::Result<Option<(usize, usize)>> {
        let mut distance = [BTreeMap::new(), BTreeMap::new()];
        let mut pending = [Some(local), Some(remote)];
        while pending.iter().any(Option::is_some) {
            for (side, next) in pending.iter_mut().enumerate() {
                let Some(id) = next.take() else { continue };
                let links = self.get(id)?;
                let depth = distance[side].len();
                if distance[side].insert(id, depth).is_some() {
                    return Err(unsupported());
                }
                if let Some(&other) = distance[1 - side].get(&id) {
                    return Ok(Some(if side == 0 {
                        (depth, other)
                    } else {
                        (other, depth)
                    }));
                }
                if let [parent] = links {
                    *next = Some(*parent);
                }
            }
        }
        Ok(None)
    }

    fn reachable(&mut self, first: ObjectId) -> io::Result<HashSet<ObjectId>> {
        let mut seen = HashSet::new();
        let mut stack = vec![first];
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend_from_slice(self.get(id)?);
            }
        }
        Ok(seen)
    }
}

pub(in crate::diff_worker::measure::refs) fn divergence(
    git: &Path,
    store: &gix_odb::Handle,
    local: &Tip<'_>,
    remote: ObjectId,
    budget: &mut Budget,
) -> io::Result<(usize, usize)> {
    let mut scratch = Vec::new();
    let shallow = boundaries(git, store, local.id, budget, &mut scratch)?;
    let mut edges = Budget(MAX_EDGES);
    let first = parents(local, &shallow, &mut edges)?;
    let mut graph = Graph {
        store,
        bytes: budget,
        edges,
        shallow,
        parents: BTreeMap::from([(local.id, first)]),
        scratch,
    };
    if let Some(counts) = graph.linear(local.id, remote)? {
        return Ok(counts);
    }
    let ours = graph.reachable(local.id)?;
    let theirs = graph.reachable(remote)?;
    Ok((
        ours.difference(&theirs).count(),
        theirs.difference(&ours).count(),
    ))
}
