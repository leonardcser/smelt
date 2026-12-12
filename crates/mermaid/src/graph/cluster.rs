//! Clusters: boxes around groups of nodes, such as flowchart subgraphs.

use std::borrow::Cow;
use std::collections::HashMap;

use super::{Dir, Edge, Graph, Kind, Layout, Node, MAX_NODES};
use crate::canvas::{Canvas, Stroke};
use crate::style::Look;
use crate::text::{self, width};
use crate::{Error, Paint};

/// A box drawn around a group of nodes, such as a flowchart subgraph or a
/// composite state.
#[derive(Clone, Debug)]
pub(crate) struct Cluster {
    pub id: String,
    /// Title, or `None` to take the label of the node with the same id.
    pub title: Option<Vec<String>>,
    pub parent: Option<usize>,
    pub look: Look,
}

/// Screen corners of a box: left, top, right, bottom.
type Rect = (usize, usize, usize, usize);

/// Cells a title takes on a cluster's top border between the corners: a
/// line cell, a space, the title, a space and a line cell.
fn title_cells(title: &str) -> usize {
    width(title) + 4
}

/// Along-axis rows of each cluster's opening and closing borders.
#[derive(Clone, Copy, Default)]
pub(super) struct ClusterRows {
    open: usize,
    close: usize,
}

impl Graph {
    pub(crate) fn add_cluster(
        &mut self,
        id: &str,
        title: Option<Vec<String>>,
        parent: Option<usize>,
    ) -> Result<usize, Error> {
        if self.clusters.len() >= MAX_NODES {
            return Err(Error::TooLarge);
        }
        self.clusters.push(Cluster {
            id: id.to_string(),
            title,
            parent,
            look: Look::default(),
        });
        Ok(self.clusters.len() - 1)
    }

    /// Whether cluster `c` is `outer` or lies inside it.
    fn within(&self, mut c: usize, outer: usize) -> bool {
        loop {
            if c == outer {
                return true;
            }
            match self.clusters[c].parent {
                Some(p) => c = p,
                None => return false,
            }
        }
    }

    /// The graph as laid out. A cluster without nodes is dropped, leaving
    /// its id as a plain node. A cluster with nodes replaces the node that
    /// shares its id: edges to it go to the first member without an
    /// incoming edge from inside the cluster, and edges from it leave the
    /// first member without an outgoing one.
    pub(super) fn folded(&self) -> Cow<'_, Graph> {
        if self.clusters.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut g = self.clone();
        g.fold();
        Cow::Owned(g)
    }

    fn fold(&mut self) {
        let ids: HashMap<&str, usize> = self
            .clusters
            .iter()
            .enumerate()
            .map(|(c, cl)| (cl.id.as_str(), c))
            .collect();
        let folded = |n: &Node| ids.get(n.id.as_str()).copied();
        let members: Vec<Vec<usize>> = (0..self.clusters.len())
            .map(|c| {
                (0..self.nodes.len())
                    .filter(|&n| {
                        let node = &self.nodes[n];
                        folded(node).is_none()
                            && node.cluster.is_some_and(|inner| self.within(inner, c))
                    })
                    .collect()
            })
            .collect();
        let mut keep = vec![true; self.nodes.len()];
        let mut into = vec![None; self.nodes.len()];
        let mut out_of = vec![None; self.nodes.len()];
        for (n, node) in self.nodes.iter().enumerate() {
            let Some(c) = folded(node).filter(|&c| !members[c].is_empty()) else {
                continue;
            };
            let inside = |m: usize| members[c].contains(&m);
            let internal: Vec<&Edge> = self
                .edges
                .iter()
                .filter(|e| e.from != e.to && inside(e.from) && inside(e.to))
                .collect();
            let first = |end: fn(&Edge) -> usize| {
                members[c]
                    .iter()
                    .copied()
                    .find(|&m| internal.iter().all(|e| end(e) != m))
                    .unwrap_or(members[c][0])
            };
            into[n] = Some(first(|e| e.to));
            out_of[n] = Some(first(|e| e.from));
            keep[n] = false;
        }
        for c in 0..self.clusters.len() {
            if self.clusters[c].title.is_none() {
                let title = match self.find(&self.clusters[c].id) {
                    Some(n) => self.nodes[n].sections[0].lines.clone(),
                    None => text::label_lines(&self.clusters[c].id),
                };
                self.clusters[c].title = Some(title);
            }
        }
        // Empty clusters go; the rest keep their order and parents.
        let mut remap = vec![None; self.clusters.len()];
        let mut clusters = Vec::new();
        for (c, cluster) in self.clusters.iter().enumerate() {
            if members[c].is_empty() {
                let node = self.find(&cluster.id).map(|n| &mut self.nodes[n]);
                if let (Some(node), Some(title)) = (node, &cluster.title) {
                    if node.sections[0].lines == text::label_lines(&cluster.id) {
                        node.set_label(title.clone());
                    }
                }
                continue;
            }
            remap[c] = Some(clusters.len());
            let mut cluster = cluster.clone();
            cluster.parent = cluster.parent.and_then(|p| remap[p]);
            clusters.push(cluster);
        }
        self.clusters = clusters;
        for edge in &mut self.edges {
            edge.from = out_of[edge.from].unwrap_or(edge.from);
            edge.to = into[edge.to].unwrap_or(edge.to);
        }
        let mut new_index = vec![0usize; self.nodes.len()];
        let mut nodes = Vec::new();
        for (n, mut node) in std::mem::take(&mut self.nodes).into_iter().enumerate() {
            if keep[n] {
                new_index[n] = nodes.len();
                node.cluster = node.cluster.and_then(|c| remap[c]);
                nodes.push(node);
            }
        }
        self.nodes = nodes;
        for edge in &mut self.edges {
            edge.from = new_index[edge.from];
            edge.to = new_index[edge.to];
        }
        self.index = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
    }
}

impl Layout<'_> {
    /// Clusters from the outermost down to `c`.
    pub(super) fn path(&self, c: Option<usize>) -> Vec<usize> {
        let mut out: Vec<usize> =
            std::iter::successors(c, |&c| self.g.clusters[c].parent).collect();
        out.reverse();
        out
    }

    /// Innermost cluster containing both `a` and `b`.
    pub(super) fn common_cluster(&self, a: Option<usize>, b: Option<usize>) -> Option<usize> {
        let (pa, pb) = (self.path(a), self.path(b));
        pa.iter()
            .zip(&pb)
            .take_while(|(x, y)| x == y)
            .last()
            .map(|(&c, _)| c)
    }

    /// Gives every cluster a border piece on both sides of each rank it
    /// covers, so ordering and placement keep other nodes out of its box.
    pub(super) fn add_borders(&mut self) -> Result<(), Error> {
        let mut spans = vec![(usize::MAX, 0); self.g.clusters.len()];
        for node in &self.nodes {
            for c in self.path(node.cluster) {
                spans[c] = (spans[c].0.min(node.rank), spans[c].1.max(node.rank));
            }
        }
        for (c, &(lo, hi)) in spans.iter().enumerate() {
            for r in lo..=hi {
                for side in 0..2 {
                    self.add_lnode(Kind::Border(c, side), Some(c), r)?;
                }
            }
        }
        self.spans = spans;
        Ok(())
    }

    /// Makes each cluster contiguous in every layer, with sibling clusters
    /// in the same order on all layers. Nodes otherwise keep their order.
    pub(super) fn group(&mut self, index: &mut [usize]) {
        if self.g.clusters.is_empty() {
            return;
        }
        let mut sum = vec![(0.0f64, 0usize); self.g.clusters.len()];
        for (n, node) in self.nodes.iter().enumerate() {
            if !matches!(node.kind, Kind::Border(..)) {
                for c in self.path(node.cluster) {
                    sum[c].0 += index[n] as f64;
                    sum[c].1 += 1;
                }
            }
        }
        // A node sorts by one item per nesting level: the key of each
        // enclosing cluster, then its own position.
        let items = |n: usize| -> Vec<(f64, usize)> {
            let node = &self.nodes[n];
            let mut items: Vec<(f64, usize)> = self
                .path(node.cluster)
                .into_iter()
                .map(|c| (sum[c].0 / sum[c].1.max(1) as f64, self.nodes.len() + c))
                .collect();
            let own = match node.kind {
                Kind::Border(_, 0) => f64::NEG_INFINITY,
                Kind::Border(..) => f64::INFINITY,
                _ => index[n] as f64,
            };
            items.push((own, n));
            items
        };
        let layers: Vec<Vec<usize>> = self
            .layers
            .iter()
            .map(|layer| {
                let mut keyed: Vec<(Vec<(f64, usize)>, usize)> =
                    layer.iter().map(|&n| (items(n), n)).collect();
                keyed.sort_by(|a, b| {
                    a.0.iter()
                        .zip(&b.0)
                        .map(|(x, y)| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)))
                        .find(|o| o.is_ne())
                        .unwrap_or(a.0.len().cmp(&b.0.len()))
                });
                keyed.into_iter().map(|(_, n)| n).collect()
            })
            .collect();
        self.layers = layers;
        for layer in &self.layers {
            for (i, &n) in layer.iter().enumerate() {
                index[n] = i;
            }
        }
    }

    /// Lines up each cluster side across the ranks it covers. Each side
    /// is one position shared by all its pieces: nodes are pushed right as
    /// far as the sides require, the high sides hug their contents, and
    /// then the low sides move right to hug theirs.
    pub(super) fn align_borders(&mut self) {
        let clusters = self.g.clusters.len();
        if clusters == 0 {
            return;
        }
        let base = self.nodes.len();
        let var = |n: usize| match self.nodes[n].kind {
            Kind::Border(c, side) => base + 2 * c + side,
            _ => n,
        };
        let total = base + 2 * clusters;
        let mut pos: Vec<usize> = (0..total)
            .map(|v| match v.checked_sub(base) {
                Some(b) if b % 2 == 1 => self.title_floor[b / 2],
                Some(_) => 0,
                None => self.nodes[v].pos,
            })
            .collect();
        let mut succ: Vec<Vec<(usize, usize)>> = vec![Vec::new(); total];
        let mut indeg = vec![0usize; total];
        let mut link = |a: usize, b: usize, sep: usize| {
            succ[a].push((b, sep));
            indeg[b] += 1;
        };
        for layer in &self.layers {
            for pair in layer.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let node = &self.nodes[a];
                link(var(a), var(b), node.cross + node.extra + self.gap(a, b));
            }
        }
        if self.vertical() {
            for (c, title) in self.titles.iter().enumerate() {
                link(base + 2 * c, base + 2 * c + 1, title_cells(title) + 1);
            }
        }
        let mut queue: Vec<usize> = (0..total).filter(|&v| indeg[v] == 0).collect();
        let mut topo = Vec::with_capacity(total);
        while let Some(v) = queue.pop() {
            topo.push(v);
            for &(w, _) in &succ[v] {
                indeg[w] -= 1;
                if indeg[w] == 0 {
                    queue.push(w);
                }
            }
        }
        // Reserve room for everything to the right before pushing nodes
        // apart. Border alignment can otherwise waste the left margin.
        if self.vertical() {
            let mut room = vec![1; total];
            for &v in topo.iter().rev() {
                if v < base {
                    room[v] = self.nodes[v].cross + self.nodes[v].extra;
                }
                for &(w, sep) in &succ[v] {
                    room[v] = room[v].max(sep + room[w]);
                }
                if v < base {
                    pos[v] = pos[v].min(self.max_width.saturating_sub(room[v]));
                }
            }
        }
        for &v in &topo {
            for &(w, sep) in &succ[v] {
                pos[w] = pos[w].max(pos[v] + sep);
            }
        }
        for &v in topo.iter().rev() {
            let low_side = v >= base && (v - base).is_multiple_of(2);
            if let Some(p) = succ[v].iter().map(|&(w, sep)| pos[w] - sep).min() {
                if low_side {
                    pos[v] = p;
                }
            }
        }
        let pos: Vec<usize> = (0..base).map(|n| pos[var(n)]).collect();
        for (node, p) in self.nodes.iter_mut().zip(pos) {
            node.pos = p;
        }
    }

    /// Widens each cluster whose title cannot sit on its top border between
    /// the edges crossing it, so the title fits past the last crossing.
    /// Returns whether any cluster grew.
    pub(super) fn make_title_room(&mut self) -> bool {
        if !self.vertical() {
            return false;
        }
        let sides = self.cluster_sides();
        let mut grew = false;
        for (c, &[lo, hi]) in sides.iter().enumerate() {
            let cells = title_cells(&self.titles[c]);
            let crossings: Vec<usize> = self
                .segs
                .iter()
                .filter_map(|s| {
                    let (n, pin, rank) = match self.dir {
                        Dir::BT => (s.upper, s.pin_u, self.spans[c].1),
                        _ => (s.lower, s.pin_l, self.spans[c].0),
                    };
                    let inside = self.path(self.nodes[n].cluster).contains(&c);
                    (self.nodes[n].rank == rank && inside).then_some(pin)
                })
                .collect();
            let fits = (lo + 1..=hi.saturating_sub(cells))
                .any(|x| (x..x + cells).all(|p| !crossings.contains(&p)));
            if let Some(&last) = crossings.iter().max().filter(|_| !fits) {
                let floor = last + cells + 1;
                if floor > hi {
                    self.title_floor[c] = floor;
                    grew = true;
                }
            }
        }
        grew
    }

    /// Blank space between a cluster border and its contents along the
    /// ranks.
    pub(super) fn band_pad(&self) -> usize {
        usize::from(!self.vertical())
    }

    /// Clusters starting (`open`) or ending at rank `r`, grouped by depth
    /// with the outermost group first.
    pub(super) fn bands(&self, r: usize, open: bool) -> Vec<Vec<usize>> {
        let mut levels: Vec<Vec<usize>> = Vec::new();
        for (c, &(lo, hi)) in self.spans.iter().enumerate() {
            if (if open { lo } else { hi }) != r {
                continue;
            }
            let depth = self.path(Some(c)).len();
            if levels.len() < depth {
                levels.resize(depth, Vec::new());
            }
            levels[depth - 1].push(c);
        }
        levels.retain(|l| !l.is_empty());
        levels
    }

    /// Lays out the opening borders of clusters that start at rank `r`,
    /// beginning at along coordinate `at`. Returns the next free one.
    pub(super) fn open_band(&mut self, r: usize, mut at: usize) -> usize {
        for level in self.bands(r, true) {
            for c in level {
                self.cluster_rows[c].open = at;
            }
            at += 1 + self.band_pad();
        }
        at
    }

    /// Lays out the closing borders of clusters that end at rank `r`,
    /// innermost first. A horizontal layout also stretches each cluster to
    /// fit its title.
    pub(super) fn close_band(&mut self, r: usize, mut at: usize) -> usize {
        for level in self.bands(r, false).into_iter().rev() {
            at += self.band_pad();
            if !self.vertical() {
                for &c in &level {
                    at = at.max(self.cluster_rows[c].open + title_cells(&self.titles[c]) + 1);
                }
            }
            for c in level {
                self.cluster_rows[c].close = at;
            }
            at += 1;
        }
        at
    }

    /// Cross positions of each cluster's low and high sides.
    pub(super) fn cluster_sides(&self) -> Vec<[usize; 2]> {
        let mut sides = vec![[0usize; 2]; self.g.clusters.len()];
        for node in &self.nodes {
            if let Kind::Border(c, side) = node.kind {
                sides[c][side] = node.pos;
            }
        }
        sides
    }

    /// Screen corners of every cluster box: left, top, right, bottom.
    fn cluster_rects(&self) -> Vec<Rect> {
        self.cluster_sides()
            .iter()
            .zip(&self.cluster_rows)
            .map(|(&[lo, hi], rows)| {
                let (ax, ay) = self.screen_point(rows.open, lo);
                let (bx, by) = self.screen_point(rows.close, hi);
                (ax.min(bx), ay.min(by), ax.max(bx), ay.max(by))
            })
            .collect()
    }

    /// Draws every cluster's border and returns the screen rectangles.
    pub(super) fn draw_cluster_frames(&self, canvas: &mut Canvas) -> Vec<Rect> {
        let rects = self.cluster_rects();
        for (&(x0, y0, x1, y1), cluster) in rects.iter().zip(&self.g.clusters) {
            canvas.set_pen(cluster.look.stroke());
            canvas.run((x0, y0), (x1, y0), Stroke::Solid);
            canvas.run((x0, y1), (x1, y1), Stroke::Solid);
            canvas.run((x0, y0), (x0, y1), Stroke::Solid);
            canvas.run((x1, y0), (x1, y1), Stroke::Solid);
        }
        canvas.set_pen(Paint::default());
        rects
    }

    /// Writes each title on its cluster's top border, clear of the edges
    /// crossing it when there is room.
    pub(super) fn draw_cluster_titles(&self, canvas: &mut Canvas, rects: &[Rect]) {
        for ((&(x0, y0, x1, _), title), cluster) in
            rects.iter().zip(&self.titles).zip(&self.g.clusters)
        {
            let inner = x1 - x0 - 1;
            let title = text::truncate(title, inner.saturating_sub(4));
            let cells = title_cells(&title);
            if title.is_empty() || cells > inner {
                continue;
            }
            let at = canvas.plain_run(y0, x0 + 1, x1, cells).unwrap_or(x0 + 1);
            canvas.set_pen(cluster.look.caption());
            canvas.text(at + 1, y0, &format!(" {title} "));
        }
        canvas.set_pen(Paint::default());
    }
}

#[cfg(test)]
mod tests {
    use crate::{flowchart, Document};

    #[test]
    fn folding_replaces_cluster_nodes_and_drops_empty_clusters() {
        let doc = Document::parse(
            "flowchart TD\nsubgraph S[Storage]\nA --> B\nend\nsubgraph Empty[Nothing]\nend\nX --> S\nS --> Empty",
        )
        .unwrap();
        let parsed = flowchart::parse(&doc).unwrap();
        let g = parsed.folded();
        let ids: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["A", "B", "X", "Empty"]);
        let edges: Vec<(&str, &str)> = g
            .edges
            .iter()
            .map(|e| (g.nodes[e.from].id.as_str(), g.nodes[e.to].id.as_str()))
            .collect();
        assert_eq!(edges, [("A", "B"), ("X", "A"), ("B", "Empty")]);
        assert_eq!(g.clusters.len(), 1);
        assert_eq!(g.nodes[3].sections[0].lines, ["Nothing"]);
    }
}
