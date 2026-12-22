use mlua::{Lua, Table, Value};
use smelt_core::lua::{TranscriptGroupSelector, TranscriptGroupSpec};
use smelt_transcript::transcript_content::ContentId;
use smelt_transcript::transcript_model::{
    BlockHistory, BlockId, ContentChannel, LayoutKey, TranscriptGroupChildMetadata,
    TranscriptPatchOperation, ViewState,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RenderNodeId {
    Block(BlockId),
    Group(u64),
}

impl RenderNodeId {
    pub fn as_block_id(self) -> Option<BlockId> {
        match self {
            Self::Block(id) => Some(id),
            Self::Group(_) => None,
        }
    }
}

pub type NodeLayoutKey = LayoutKey;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderNode {
    Block { id: BlockId, block_index: usize },
    Group(Box<RenderGroupNode>),
}

impl RenderNode {
    pub fn block_ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        let (single, children) = match self {
            Self::Block { id, .. } => (Some(*id), &[][..]),
            Self::Group(group) => (None, group.children.as_slice()),
        };
        single
            .into_iter()
            .chain(children.iter().map(|child| child.id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderGroupChild {
    pub id: BlockId,
    pub content_revision: u64,
    pub presentation_revision: u64,
    pub metadata: TranscriptGroupChildMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderGroupNode {
    pub id: u64,
    pub name: String,
    pub bucket: String,
    pub child_range: Range<usize>,
    pub children: Vec<RenderGroupChild>,
    pub presentation_revision: u64,
    pub default_view_state: ViewState,
}

impl RenderGroupNode {
    pub fn child_ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.children.iter().map(|child| child.id)
    }

    fn update_child_revision(
        &mut self,
        history: &BlockHistory,
        id: BlockId,
        presentation_changed: bool,
    ) -> bool {
        let Some(child) = self.children.iter_mut().find(|child| child.id == id) else {
            return false;
        };
        let key = history.resolve_key(
            id,
            LayoutKey {
                width: 0,
                view_state: ViewState::Expanded,
                content_hash: 0,
                sidecar_hash: 0,
            },
        );
        child.content_revision = key.content_hash;
        child.presentation_revision = key.sidecar_hash;
        if presentation_changed {
            child.metadata = history
                .group_child_metadata(id)
                .expect("group child remains in transcript history");
        }
        true
    }
}

impl RenderNode {
    pub fn id(&self) -> RenderNodeId {
        match self {
            Self::Block { id, .. } => RenderNodeId::Block(*id),
            Self::Group(group) => RenderNodeId::Group(group.id),
        }
    }
}

pub const TRANSCRIPT_APPEND_HEADROOM: usize = 64;

#[derive(Clone, Debug, Default)]
struct RenderNodeIndex {
    blocks: Vec<(BlockId, usize)>,
    groups: HashMap<u64, usize>,
}

impl RenderNodeIndex {
    fn for_nodes(nodes: &[RenderNode]) -> Self {
        let mut index = Self {
            blocks: Vec::with_capacity(nodes.len().saturating_add(TRANSCRIPT_APPEND_HEADROOM)),
            groups: HashMap::new(),
        };
        for (node_index, node) in nodes.iter().enumerate() {
            match node.id() {
                RenderNodeId::Block(id) => index.blocks.push((id, node_index)),
                RenderNodeId::Group(id) => {
                    index.groups.insert(id, node_index);
                }
            }
        }
        index.blocks.sort_unstable_by_key(|(id, _)| *id);
        index
    }

    fn insert(&mut self, id: RenderNodeId, node_index: usize) {
        match id {
            RenderNodeId::Block(id) => match self.blocks.binary_search_by_key(&id, |(id, _)| *id) {
                Ok(pos) => self.blocks[pos] = (id, node_index),
                Err(pos) => self.blocks.insert(pos, (id, node_index)),
            },
            RenderNodeId::Group(id) => {
                self.groups.insert(id, node_index);
            }
        }
    }

    fn get(&self, id: RenderNodeId) -> Option<usize> {
        match id {
            RenderNodeId::Block(id) => self
                .blocks
                .binary_search_by_key(&id, |(id, _)| *id)
                .ok()
                .map(|pos| self.blocks[pos].1),
            RenderNodeId::Group(id) => self.groups.get(&id).copied(),
        }
    }

    fn contains(&self, id: RenderNodeId) -> bool {
        self.get(id).is_some()
    }

    fn truncate_from(&mut self, index: usize) {
        self.blocks.retain(|(_, node_index)| *node_index < index);
        self.groups.retain(|_, node_index| *node_index < index);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptDefaultViewPolicy {
    block_kinds: HashMap<String, ViewState>,
    tools: HashMap<String, ViewState>,
    /// Delivery events, which take precedence over the `delivery` kind.
    events: HashMap<String, ViewState>,
    /// Views that replace a group's own default, or None to keep it off.
    groups: HashMap<String, Option<ViewState>>,
}

impl Default for TranscriptDefaultViewPolicy {
    fn default() -> Self {
        Self::for_preset(TranscriptPreset::Default, HashMap::new())
    }
}

/// How much of a turn `smelt.settings.transcript.preset` shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TranscriptPreset {
    /// Previews of thinking and commands, one line per read, full new files.
    #[default]
    Default,
    /// One line per tool call in groups of related calls, without thinking.
    Condensed,
    /// The default with all that it previews expanded, such as thinking and
    /// commands.
    Full,
}

impl TranscriptPreset {
    fn parse(value: &str) -> mlua::Result<Self> {
        match value {
            "default" => Ok(Self::Default),
            "condensed" => Ok(Self::Condensed),
            "full" => Ok(Self::Full),
            other => Err(mlua::Error::external(format!(
                "unknown preset `{other}`; expected \"default\", \"condensed\", or \"full\""
            ))),
        }
    }
}

fn view_states<const N: usize>(entries: [(&str, ViewState); N]) -> HashMap<String, ViewState> {
    entries
        .into_iter()
        .map(|(name, state)| (name.to_string(), state))
        .collect()
}

impl TranscriptDefaultViewPolicy {
    /// The policy of `preset`, before the user's `view` settings. The
    /// condensed preset treats every tool alike, so it ignores `tool_views`,
    /// the views tools declare.
    fn for_preset(preset: TranscriptPreset, tool_views: HashMap<String, ViewState>) -> Self {
        use ViewState::{Collapsed, Expanded, Hidden, Peek};

        let mut policy = Self {
            block_kinds: view_states([
                ("thinking", Peek),
                ("compacted", Collapsed),
                ("compaction_preview", Peek),
                ("delivery", Peek),
            ]),
            tools: HashMap::new(),
            events: view_states([("notice", Collapsed), ("process_ended", Collapsed)]),
            groups: HashMap::new(),
        };
        if preset == TranscriptPreset::Condensed {
            policy
                .block_kinds
                .extend(view_states([("thinking", Hidden), ("tool", Collapsed)]));
            policy.groups.insert("edit".to_string(), Some(Collapsed));
            return policy;
        }
        // Listed here instead of in each presentation, so that they hold when a
        // user replaces the presentation or the plugin of the tool is off.
        policy.tools = view_states([
            ("load_skill", Collapsed),
            ("read_file", Collapsed),
            ("grep", Collapsed),
            ("glob", Collapsed),
            ("web_fetch", Collapsed),
            ("enter_worktree", Collapsed),
            ("bash", Peek),
        ]);
        policy.tools.extend(tool_views);
        if preset == TranscriptPreset::Full {
            for state in policy
                .block_kinds
                .values_mut()
                .chain(policy.tools.values_mut())
            {
                if *state == Peek {
                    *state = Expanded;
                }
            }
            policy.groups.insert("execute".to_string(), Some(Expanded));
        }
        policy
    }

    pub fn from_lua(lua: &smelt_core::lua::runtime::LuaRuntime) -> Self {
        let tool_views = lua.transcript_tool_views();
        let settings = transcript_settings(&lua.lua).unwrap_or_else(|err| {
            lua.record_error(format!("smelt.settings.transcript: {err}"));
            None
        });
        let Some(settings) = settings else {
            return Self::for_preset(TranscriptPreset::Default, tool_views);
        };
        let preset = settings
            .get::<Option<String>>("preset")
            .and_then(|preset| {
                preset.map_or(Ok(TranscriptPreset::Default), |preset| {
                    TranscriptPreset::parse(&preset)
                })
            })
            .unwrap_or_else(|err| {
                lua.record_error(format!("smelt.settings.transcript.preset: {err}"));
                TranscriptPreset::Default
            });
        let mut policy = Self::for_preset(preset, tool_views);
        if let Err(err) = policy.apply_view_settings(&settings) {
            lua.record_error(format!("smelt.settings.transcript.view: {err}"));
        }
        policy
    }

    fn apply_view_settings(&mut self, transcript: &Table) -> mlua::Result<()> {
        let config = transcript.get::<Option<Table>>("view")?;
        let Some(config) = config else { return Ok(()) };

        apply_view_section(&config, "blocks", &mut self.block_kinds)?;
        apply_view_section(&config, "tools", &mut self.tools)?;
        apply_view_section(&config, "events", &mut self.events)?;
        apply_group_view_section(&config, &mut self.groups)?;
        Ok(())
    }

    /// The registered groups to plan. Runs continue through hidden blocks, so
    /// a block nobody sees does not split a group.
    pub fn planned_groups(&self, specs: Vec<TranscriptGroupSpec>) -> Vec<TranscriptGroupSpec> {
        // Single tools and events can show although their kind is hidden.
        let mut hidden: Vec<_> = self
            .block_kinds
            .iter()
            .filter(|(kind, state)| {
                **state == ViewState::Hidden && !matches!(kind.as_str(), "tool" | "delivery")
            })
            .map(|(kind, _)| TranscriptGroupSelector {
                kind: Some(kind.clone()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            })
            .collect();
        hidden.sort_unstable_by(|left, right| left.kind.cmp(&right.kind));
        specs
            .into_iter()
            .filter(|spec| {
                let view = self.groups.get(&spec.name).copied();
                view.unwrap_or(spec.default_view).is_some()
            })
            .map(|mut spec| {
                spec.through.extend_from_slice(&hidden);
                spec
            })
            .collect()
    }

    pub fn node_default_view_state(&self, history: &BlockHistory, node: &RenderNode) -> ViewState {
        match node {
            RenderNode::Block { id, .. } => self.block_view_state(
                history.tool_name(*id),
                history.delivery_event(*id),
                history.block_kind(*id),
            ),
            RenderNode::Group(group) => self
                .groups
                .get(&group.name)
                .copied()
                .flatten()
                .unwrap_or(group.default_view_state),
        }
    }

    /// The view state of a block with tool `tool`, delivery `delivery`, and
    /// kind `kind`: the most specific setting wins.
    fn block_view_state(
        &self,
        tool: Option<&str>,
        delivery: Option<&protocol::DeliveryEvent>,
        kind: Option<&str>,
    ) -> ViewState {
        tool.and_then(|name| self.tools.get(name))
            .or_else(|| delivery.and_then(|event| self.events.get(event.event_type())))
            .or_else(|| kind.and_then(|kind| self.block_kinds.get(kind)))
            .copied()
            .unwrap_or(ViewState::Expanded)
    }

    #[cfg(test)]
    fn block_default_view_state(
        &self,
        block: &smelt_transcript::transcript_model::Block,
    ) -> ViewState {
        self.block_view_state(
            tool_name(block),
            block.delivery_event(),
            Some(block_kind(block)),
        )
    }
}

/// The `smelt.settings.transcript` table.
fn transcript_settings(lua: &Lua) -> mlua::Result<Option<Table>> {
    let Some(smelt) = lua.globals().get::<Option<Table>>("smelt")? else {
        return Ok(None);
    };
    let Some(settings) = smelt.get::<Option<Table>>("settings")? else {
        return Ok(None);
    };
    settings.get("transcript")
}

fn apply_view_section(
    config: &Table,
    name: &str,
    target: &mut HashMap<String, ViewState>,
) -> mlua::Result<()> {
    let section = config.get::<Option<Table>>(name)?;
    let Some(section) = section else {
        return Ok(());
    };
    for pair in section.pairs::<String, Value>() {
        let (key, value) = pair?;
        if let Some(view_state) = lua_view_state(value)? {
            target.insert(key, view_state);
        }
    }
    Ok(())
}

fn apply_group_view_section(
    config: &Table,
    groups: &mut HashMap<String, Option<ViewState>>,
) -> mlua::Result<()> {
    let section = config.get::<Option<Table>>("groups")?;
    let Some(section) = section else {
        return Ok(());
    };
    for pair in section.pairs::<String, Value>() {
        let (key, value) = pair?;
        if matches!(value, Value::Boolean(false) | Value::Nil) {
            groups.insert(key, None);
        } else if let Some(view_state) = lua_view_state(value)? {
            groups.insert(key, Some(view_state));
        }
    }
    Ok(())
}

fn lua_view_state(value: Value) -> mlua::Result<Option<ViewState>> {
    match value {
        Value::String(s) => parse_view_state(&s.to_str()?).map(Some),
        Value::Table(t) => match t.get::<Option<String>>("default_view")?.as_deref() {
            Some(value) => parse_view_state(value).map(Some),
            None => Ok(None),
        },
        Value::Nil | Value::Boolean(false) => Ok(None),
        other => Err(mlua::Error::external(format!(
            "expected \"hidden\", \"collapsed\", \"peek\", or \"expanded\", got {}",
            other.type_name()
        ))),
    }
}

fn parse_view_state(name: &str) -> mlua::Result<ViewState> {
    name.parse().map_err(mlua::Error::external::<String>)
}

/// `requested` for a node with view `default`: closing a node that is hidden by
/// default hides it again.
fn folded_to(default: ViewState, requested: ViewState) -> ViewState {
    match (default, requested) {
        (ViewState::Hidden, ViewState::Collapsed) => ViewState::Hidden,
        _ => requested,
    }
}

#[derive(Clone, Debug, Default)]
pub struct TranscriptPresentationState {
    overrides: HashMap<RenderNodeId, ViewState>,
    generation: u64,
    /// Nodes changed by recent generations, complete for generations after
    /// `changes_floor`. Lets row indexes patch single folds instead of
    /// remeasuring every node.
    changes: VecDeque<(u64, RenderNodeId)>,
    changes_floor: u64,
}

const PRESENTATION_CHANGE_LOG_CAPACITY: usize = 64;
/// View state overrides kept for nodes outside the scene.
const PRESENTATION_OVERRIDE_CAPACITY: usize = 4096;

impl TranscriptPresentationState {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Nodes whose view state changed after `generation`, or `None` when the
    /// change log no longer covers it.
    pub fn changed_since(
        &self,
        generation: u64,
    ) -> Option<impl Iterator<Item = RenderNodeId> + '_> {
        (generation >= self.changes_floor && generation <= self.generation).then(|| {
            self.changes
                .iter()
                .filter(move |(changed_at, _)| *changed_at > generation)
                .map(|(_, id)| *id)
        })
    }

    pub fn effective_view_state(
        &self,
        policy: &TranscriptDefaultViewPolicy,
        plan: &TranscriptScene,
        history: &BlockHistory,
        index: usize,
    ) -> Option<ViewState> {
        let id = plan.node_id(index)?;
        self.overrides
            .get(&id)
            .copied()
            .or_else(|| plan.node_default_view_state(policy, history, index))
    }

    pub fn set(
        &mut self,
        policy: &TranscriptDefaultViewPolicy,
        plan: &TranscriptScene,
        history: &BlockHistory,
        id: RenderNodeId,
        view_state: ViewState,
    ) -> bool {
        if !plan.contains_id(id) {
            return false;
        }
        let Some(default) = plan.node_default_view_state_by_id(policy, history, id) else {
            return false;
        };
        let view_state = folded_to(default, view_state);
        let changed = if view_state == default {
            self.overrides.remove(&id).is_some()
        } else if self.overrides.get(&id) == Some(&view_state) {
            false
        } else {
            self.overrides.insert(id, view_state);
            true
        };
        if changed {
            self.bump();
            self.changes.push_back((self.generation, id));
            if self.changes.len() > PRESENTATION_CHANGE_LOG_CAPACITY {
                if let Some((changed_at, _)) = self.changes.pop_front() {
                    self.changes_floor = changed_at;
                }
            }
        }
        changed
    }

    pub fn toggle(
        &mut self,
        policy: &TranscriptDefaultViewPolicy,
        plan: &TranscriptScene,
        history: &BlockHistory,
        id: RenderNodeId,
    ) -> bool {
        let Some(index) = plan.index_of(id) else {
            return false;
        };
        let Some(current) = self.effective_view_state(policy, plan, history, index) else {
            return false;
        };
        let Some(default) = plan.node_default_view_state(policy, history, index) else {
            return false;
        };
        let next = if matches!(current, ViewState::Expanded) {
            if matches!(default, ViewState::Expanded) {
                ViewState::Collapsed
            } else {
                default
            }
        } else {
            ViewState::Expanded
        };
        self.set(policy, plan, history, id, next)
    }

    pub fn set_all(
        &mut self,
        policy: &TranscriptDefaultViewPolicy,
        plan: &TranscriptScene,
        history: &BlockHistory,
        view_state: ViewState,
    ) -> bool {
        let _perf = smelt_perf::perf::begin("transcript:presentation:set_all");
        let mut changed = false;
        for (index, node) in plan.nodes.iter().enumerate() {
            let id = node.id();
            let Some(default) = plan.node_default_view_state(policy, history, index) else {
                continue;
            };
            let view_state = folded_to(default, view_state);
            changed |= if view_state == default {
                self.overrides.remove(&id).is_some()
            } else {
                self.overrides.insert(id, view_state) != Some(view_state)
            };
        }
        if changed {
            // Too many nodes changed for the change log to list them.
            self.bump();
            self.changes.clear();
            self.changes_floor = self.generation;
        }
        changed
    }

    /// Drops the overrides of nodes that are not `live` once there are more
    /// than `PRESENTATION_OVERRIDE_CAPACITY`. Node ids are stable, so below
    /// that a node keeps its view state while it is out of the scene.
    pub fn prune(&mut self, live: impl Fn(RenderNodeId) -> bool) {
        if self.overrides.len() <= PRESENTATION_OVERRIDE_CAPACITY {
            return;
        }
        let before = self.overrides.len();
        self.overrides.retain(|id, _| live(*id));
        if self.overrides.len() != before {
            self.bump();
            self.changes.clear();
            self.changes_floor = self.generation;
        }
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Nodes `0..len` are unchanged since scene `revision`.
#[derive(Clone, Copy, Debug)]
struct TranscriptScenePrefix {
    len: usize,
    revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentAppend {
    pub content_id: ContentId,
    pub channel: ContentChannel,
    pub byte_range: Range<usize>,
}

#[derive(Default)]
pub struct TranscriptSceneRefresh {
    pub changed_blocks: HashSet<BlockId>,
    pub appended_ranges: HashMap<BlockId, Vec<ContentAppend>>,
    pub structure_changed: bool,
    pub prune_required: bool,
}

#[derive(Default)]
struct ContentPatchRefresh {
    changed_blocks: HashSet<BlockId>,
    appended_ranges: HashMap<BlockId, Vec<ContentAppend>>,
}

#[derive(Clone, Debug)]
pub struct TranscriptScene {
    pub history_generation: u64,
    pub history_order_generation: u64,
    history_patch_revision: u64,
    history_order_len: usize,
    pub group_generation: u64,
    pub nodes: Vec<RenderNode>,
    node_index: RenderNodeIndex,
    grouped_block_index_by_id: HashMap<BlockId, usize>,
    pub revision: u64,
    stable_prefix: Option<TranscriptScenePrefix>,
}

impl TranscriptScene {
    pub fn empty() -> Self {
        Self {
            history_generation: 0,
            history_order_generation: 0,
            history_patch_revision: 0,
            history_order_len: 0,
            group_generation: 0,
            nodes: Vec::new(),
            node_index: RenderNodeIndex::default(),
            grouped_block_index_by_id: HashMap::new(),
            revision: 0,
            stable_prefix: None,
        }
    }

    #[cfg(test)]
    pub fn for_history_with_groups(
        history: &BlockHistory,
        groups: &[TranscriptGroupSpec],
        group_generation: u64,
    ) -> Self {
        let _perf = smelt_perf::perf::begin("transcript:transcript_scene");
        Self::build_for_history_with_groups(history, groups, group_generation)
    }

    /// Makes the next refresh plan every group again, for a policy change that
    /// the registry's group generation does not show.
    pub fn invalidate_groups(&mut self) {
        self.group_generation = u64::MAX;
    }

    pub fn refresh_for_history_with_groups(
        &mut self,
        history: &BlockHistory,
        groups: &[TranscriptGroupSpec],
        group_generation: u64,
    ) -> TranscriptSceneRefresh {
        let _perf = smelt_perf::perf::begin("transcript:transcript_scene");
        if self.group_generation == group_generation {
            if let Some(content) = self.try_apply_content_patches(history) {
                smelt_perf::perf::record_value("transcript:transcript_scene:reused", 1);
                return TranscriptSceneRefresh {
                    changed_blocks: content.changed_blocks,
                    appended_ranges: content.appended_ranges,
                    structure_changed: false,
                    prune_required: false,
                };
            }
        }
        if let Some(prune_required) =
            self.try_refresh_incremental(history, groups, group_generation)
        {
            self.history_patch_revision = history.patch_revision();
            smelt_perf::perf::record_value("transcript:transcript_scene:reused", 1);
            return TranscriptSceneRefresh {
                changed_blocks: HashSet::new(),
                appended_ranges: HashMap::new(),
                structure_changed: true,
                prune_required,
            };
        }
        smelt_perf::perf::record_value("transcript:transcript_scene:reused", 0);
        let next_revision = self.revision.wrapping_add(1);
        *self = Self::build_for_history_with_groups(history, groups, group_generation);
        self.revision = next_revision;
        TranscriptSceneRefresh {
            changed_blocks: HashSet::new(),
            appended_ranges: HashMap::new(),
            structure_changed: true,
            prune_required: true,
        }
    }

    fn update_group_child_revision(
        &mut self,
        history: &BlockHistory,
        id: BlockId,
        patch_revision: u64,
        presentation_changed: bool,
    ) {
        let Some(index) = self.grouped_block_index_by_id.get(&id).copied() else {
            return;
        };
        let Some(RenderNode::Group(group)) = self.nodes.get_mut(index) else {
            return;
        };
        if !group.update_child_revision(history, id, presentation_changed) {
            return;
        }
        if presentation_changed {
            group.presentation_revision = smelt_transcript::hash::hash_serializable(&(
                group.presentation_revision,
                patch_revision,
                id,
            ));
        }
    }

    fn try_apply_content_patches(&mut self, history: &BlockHistory) -> Option<ContentPatchRefresh> {
        if self.history_patch_revision == history.patch_revision() {
            return (self.history_generation == history.generation())
                .then(ContentPatchRefresh::default);
        }
        let mut content = ContentPatchRefresh::default();
        let mut replaced_blocks = HashSet::new();
        let mut scene_changed = false;
        for patch in history.patches_since(self.history_patch_revision)? {
            for operation in &patch.operations {
                match operation {
                    TranscriptPatchOperation::Append {
                        id,
                        content_id,
                        channel,
                        byte_range,
                    } => {
                        scene_changed = true;
                        content.changed_blocks.insert(*id);
                        self.update_group_child_revision(
                            history,
                            *id,
                            patch.revision,
                            byte_range.start == 0,
                        );
                        if !replaced_blocks.contains(id) {
                            content
                                .appended_ranges
                                .entry(*id)
                                .or_default()
                                .push(ContentAppend {
                                    content_id: *content_id,
                                    channel: *channel,
                                    byte_range: byte_range.clone(),
                                });
                        }
                    }
                    TranscriptPatchOperation::Replace { id } => {
                        scene_changed = true;
                        content.changed_blocks.insert(*id);
                        content.appended_ranges.remove(id);
                        replaced_blocks.insert(*id);
                        self.update_group_child_revision(history, *id, patch.revision, true);
                    }
                    TranscriptPatchOperation::SetStatus { id }
                    | TranscriptPatchOperation::SetSideState { id }
                    | TranscriptPatchOperation::Commit { id } => {
                        scene_changed = true;
                        content.changed_blocks.insert(*id);
                        self.update_group_child_revision(history, *id, patch.revision, true);
                    }
                    TranscriptPatchOperation::SetAnimationState { .. } => {}
                    TranscriptPatchOperation::Insert { .. }
                    | TranscriptPatchOperation::Remove { .. }
                    | TranscriptPatchOperation::Reset => return None,
                }
            }
        }
        self.history_generation = history.generation();
        self.history_patch_revision = history.patch_revision();
        if scene_changed {
            self.stable_prefix = None;
            self.revision = self.revision.wrapping_add(1);
        }
        Some(content)
    }

    fn build_for_history_with_groups(
        history: &BlockHistory,
        groups: &[TranscriptGroupSpec],
        group_generation: u64,
    ) -> Self {
        let nodes = {
            let _perf = smelt_perf::perf::begin("transcript:transcript_scene:build_nodes");
            build_nodes(history, groups)
        };
        let node_index = {
            let _perf = smelt_perf::perf::begin("transcript:transcript_scene:node_index");
            RenderNodeIndex::for_nodes(&nodes)
        };
        let mut grouped_block_index_by_id = HashMap::new();
        {
            let _perf = smelt_perf::perf::begin("transcript:transcript_scene:grouped_block_index");
            for (index, node) in nodes.iter().enumerate() {
                if let RenderNode::Group(group) = node {
                    for id in group.child_ids() {
                        grouped_block_index_by_id.insert(id, index);
                    }
                }
            }
        }
        Self {
            history_generation: history.generation(),
            history_order_generation: history.order_generation(),
            history_patch_revision: history.patch_revision(),
            history_order_len: history.window().len(),
            group_generation,
            nodes,
            node_index,
            grouped_block_index_by_id,
            revision: 1,
            stable_prefix: None,
        }
    }

    fn try_refresh_incremental(
        &mut self,
        history: &BlockHistory,
        groups: &[TranscriptGroupSpec],
        group_generation: u64,
    ) -> Option<bool> {
        if groups.is_empty() && !self.grouped_block_index_by_id.is_empty() {
            return None;
        }
        if !groups.is_empty() && self.group_generation != group_generation {
            return None;
        }
        let old_order_len = self.history_order_len;
        if old_order_len > history.window().len() {
            return None;
        }
        let changed_from = self.changed_from(history)?.min(old_order_len);
        let (rebuild_from_block, truncate_from_node) =
            self.rebuild_start(history, groups, changed_from, old_order_len)?;
        let old_revision = self.revision;
        let old_node_len = self.nodes.len();
        let prune_required = truncate_from_node < old_node_len;
        self.truncate_from(truncate_from_node);
        {
            let _perf = smelt_perf::perf::begin("transcript:transcript_scene:append_nodes");
            for node in build_nodes_from(history, groups, rebuild_from_block) {
                self.push_node(node);
            }
        }
        self.history_generation = history.generation();
        self.history_order_generation = history.order_generation();
        self.history_order_len = history.window().len();
        self.group_generation = group_generation;
        self.revision = self.revision.wrapping_add(1);
        self.stable_prefix = Some(TranscriptScenePrefix {
            len: truncate_from_node,
            revision: old_revision,
        });
        Some(prune_required)
    }

    /// The first window index the patches since the last refresh may have
    /// changed, or `None` when they reset the window.
    fn changed_from(&self, history: &BlockHistory) -> Option<usize> {
        let mut from = history.window().len();
        for patch in history.patches_since(self.history_patch_revision)? {
            for operation in &patch.operations {
                match operation {
                    TranscriptPatchOperation::Insert { index, .. }
                    | TranscriptPatchOperation::Remove { index, .. } => from = from.min(*index),
                    TranscriptPatchOperation::Reset => return None,
                    TranscriptPatchOperation::Append { id, .. }
                    | TranscriptPatchOperation::Replace { id }
                    | TranscriptPatchOperation::SetStatus { id }
                    | TranscriptPatchOperation::SetSideState { id }
                    | TranscriptPatchOperation::SetAnimationState { id }
                    | TranscriptPatchOperation::Commit { id } => {
                        if let Some(index) = history.window_position(*id) {
                            from = from.min(index);
                        }
                    }
                }
            }
        }
        Some(from)
    }

    /// The first block to rebuild and the first node to drop when blocks from
    /// `changed_from` on may differ. Restarts at the beginning of any existing
    /// group run that reaches into the changed suffix.
    ///
    /// Only the window before `changed_from` is the same as when the nodes
    /// were built, so the nodes to keep end with the node of the block just
    /// before it: the block now at `changed_from` can be one that an earlier
    /// node holds, or none does.
    fn rebuild_start(
        &self,
        history: &BlockHistory,
        groups: &[TranscriptGroupSpec],
        changed_from: usize,
        old_order_len: usize,
    ) -> Option<(usize, usize)> {
        let mut start = changed_from;
        loop {
            if !groups.is_empty() {
                start = group_append_recompute_start(history, groups, start);
            }
            if start >= old_order_len {
                return Some((old_order_len, self.nodes.len()));
            }
            let Some(last_kept) = start.checked_sub(1) else {
                return Some((0, 0));
            };
            let last_kept_id = *history.window().get(last_kept)?;
            let node = self.index_for_block(last_kept_id)?;
            match self.nodes.get(node)? {
                RenderNode::Group(group) if group.children.last()?.id != last_kept_id => {
                    let first_id = group.children.first()?.id;
                    start = history.window()[..=last_kept]
                        .iter()
                        .rposition(|id| *id == first_id)?;
                }
                _ => return Some((start, node + 1)),
            }
        }
    }

    fn push_node(&mut self, node: RenderNode) {
        let index = self.nodes.len();
        self.node_index.insert(node.id(), index);
        if let RenderNode::Group(group) = &node {
            for id in group.child_ids() {
                self.grouped_block_index_by_id.insert(id, index);
            }
        }
        self.nodes.push(node);
    }

    fn truncate_from(&mut self, index: usize) {
        self.nodes.truncate(index);
        self.node_index.truncate_from(index);
        self.grouped_block_index_by_id
            .retain(|_, node_index| *node_index < index);
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The node count and revision of the prefix the last refresh kept.
    pub fn stable_prefix(&self) -> Option<(usize, u64)> {
        self.stable_prefix
            .map(|prefix| (prefix.len, prefix.revision))
    }

    pub fn node(&self, index: usize) -> Option<&RenderNode> {
        self.nodes.get(index)
    }

    pub fn node_id(&self, index: usize) -> Option<RenderNodeId> {
        self.nodes.get(index).map(RenderNode::id)
    }

    #[cfg(test)]
    pub fn ids(&self) -> impl Iterator<Item = RenderNodeId> + '_ {
        self.nodes.iter().map(RenderNode::id)
    }

    pub fn contains_id(&self, id: RenderNodeId) -> bool {
        self.node_index.contains(id)
    }

    pub fn index_of(&self, id: RenderNodeId) -> Option<usize> {
        self.node_index.get(id)
    }

    pub fn index_for_block(&self, id: BlockId) -> Option<usize> {
        self.node_index
            .get(RenderNodeId::Block(id))
            .or_else(|| self.grouped_block_index_by_id.get(&id).copied())
    }

    pub fn push_block_ids_for_node(&self, index: usize, out: &mut Vec<BlockId>) -> bool {
        let Some(node) = self.nodes.get(index) else {
            return false;
        };
        out.extend(node.block_ids());
        true
    }

    pub fn representative_block_id_for_node(&self, index: usize) -> Option<BlockId> {
        match self.nodes.get(index)? {
            RenderNode::Block { id, .. } => Some(*id),
            RenderNode::Group(group) => group.children.first().map(|child| child.id),
        }
    }

    pub fn node_default_view_state(
        &self,
        policy: &TranscriptDefaultViewPolicy,
        history: &BlockHistory,
        index: usize,
    ) -> Option<ViewState> {
        self.nodes
            .get(index)
            .map(|node| policy.node_default_view_state(history, node))
    }

    pub fn node_default_view_state_by_id(
        &self,
        policy: &TranscriptDefaultViewPolicy,
        history: &BlockHistory,
        id: RenderNodeId,
    ) -> Option<ViewState> {
        self.index_of(id)
            .and_then(|index| self.node_default_view_state(policy, history, index))
    }

    pub fn node_key(
        &self,
        policy: &TranscriptDefaultViewPolicy,
        history: &BlockHistory,
        presentation: &TranscriptPresentationState,
        index: usize,
        base_key: LayoutKey,
    ) -> Option<NodeLayoutKey> {
        let view_state = presentation.effective_view_state(policy, self, history, index)?;
        self.node_key_with_view_state(history, index, base_key, view_state)
    }

    pub fn node_key_with_view_state(
        &self,
        history: &BlockHistory,
        index: usize,
        base_key: LayoutKey,
        view_state: ViewState,
    ) -> Option<NodeLayoutKey> {
        match self.nodes.get(index)? {
            RenderNode::Block { id, .. } => Some(history.resolve_key(
                *id,
                LayoutKey {
                    width: base_key.width,
                    view_state,
                    content_hash: 0,
                    sidecar_hash: 0,
                },
            )),
            RenderNode::Group(group) => Some(LayoutKey {
                width: base_key.width,
                view_state,
                content_hash: group.id,
                sidecar_hash: smelt_transcript::hash::hash_serializable(&(
                    group.presentation_revision,
                    self.group_generation,
                    view_state,
                )),
            }),
        }
    }

    pub fn rendered_node_gap(
        &self,
        history: &BlockHistory,
        index: usize,
        rendered_rows: usize,
    ) -> u16 {
        if rendered_rows == 0 {
            return 0;
        }
        self.node_start_block_index(index)
            .map(|block_index| history.block_gap(block_index))
            .unwrap_or(0)
    }

    fn node_start_block_index(&self, index: usize) -> Option<usize> {
        match self.nodes.get(index)? {
            RenderNode::Block { block_index, .. } => Some(*block_index),
            RenderNode::Group(group) => Some(group.child_range.start),
        }
    }
}

#[derive(serde::Serialize)]
struct GroupIdKey<'a> {
    name: &'a str,
    bucket: &'a str,
    first_child: BlockId,
}

fn render_group_child(history: &BlockHistory, id: BlockId) -> RenderGroupChild {
    let key = history.resolve_key(
        id,
        LayoutKey {
            width: 0,
            view_state: ViewState::Expanded,
            content_hash: 0,
            sidecar_hash: 0,
        },
    );
    RenderGroupChild {
        id,
        content_revision: key.content_hash,
        presentation_revision: key.sidecar_hash,
        metadata: history
            .group_child_metadata(id)
            .expect("group child exists in transcript history"),
    }
}

fn build_nodes(history: &BlockHistory, groups: &[TranscriptGroupSpec]) -> Vec<RenderNode> {
    build_nodes_from(history, groups, 0)
}

fn build_nodes_from(
    history: &BlockHistory,
    groups: &[TranscriptGroupSpec],
    start: usize,
) -> Vec<RenderNode> {
    if groups.is_empty() {
        let remaining = history.window().len().saturating_sub(start);
        let headroom = if start == 0 {
            TRANSCRIPT_APPEND_HEADROOM
        } else {
            0
        };
        let mut nodes = Vec::with_capacity(remaining.saturating_add(headroom));
        nodes.extend(
            history
                .window()
                .iter()
                .copied()
                .enumerate()
                .skip(start)
                .map(|(block_index, id)| RenderNode::Block { id, block_index }),
        );
        return nodes;
    }

    let mut nodes = Vec::new();
    let mut index = start;
    while index < history.window().len() {
        let Some((spec, bucket, end)) = matching_group_run(history, groups, index) else {
            nodes.push(RenderNode::Block {
                id: history.window()[index],
                block_index: index,
            });
            index += 1;
            continue;
        };

        let children = history.window()[index..end]
            .iter()
            .copied()
            .map(|id| render_group_child(history, id))
            .collect::<Vec<_>>();
        let id = smelt_transcript::hash::hash_serializable(&GroupIdKey {
            name: &spec.name,
            bucket: &bucket,
            first_child: children[0].id,
        });
        let presentation_revision = smelt_transcript::hash::hash_serializable(&(
            id,
            children
                .iter()
                .map(|child| (child.id, child.presentation_revision))
                .collect::<Vec<_>>(),
        ));
        nodes.push(RenderNode::Group(Box::new(RenderGroupNode {
            id,
            name: spec.name.clone(),
            bucket,
            child_range: index..end,
            children,
            presentation_revision,
            default_view_state: spec.default_view.unwrap_or_default(),
        })));
        index = end;
    }
    nodes
}

fn group_append_recompute_start(
    history: &BlockHistory,
    groups: &[TranscriptGroupSpec],
    old_order_len: usize,
) -> usize {
    if old_order_len == 0 || old_order_len >= history.window().len() {
        return old_order_len;
    }
    let mut start = old_order_len;
    while start > 0 && can_share_group_run(history, groups, start - 1, start) {
        start -= 1;
    }
    start
}

fn can_share_group_run(
    history: &BlockHistory,
    groups: &[TranscriptGroupSpec],
    left: usize,
    right: usize,
) -> bool {
    same_side_of_pending(history, left, right)
        && groups.iter().any(|spec| {
            let member = |index| selector_matches(history, spec, index);
            match (member(left), member(right)) {
                (true, true) => {
                    group_bucket(history, spec, left).unwrap_or_else(|| spec.name.clone())
                        == group_bucket(history, spec, right).unwrap_or_else(|| spec.name.clone())
                }
                (true, false) => passes_through(history, spec, right),
                (false, true) => passes_through(history, spec, left),
                (false, false) => {
                    passes_through(history, spec, left) && passes_through(history, spec, right)
                }
            }
        })
}

/// Pending blocks group only with each other: a group renders as pending or
/// not as a whole.
fn same_side_of_pending(history: &BlockHistory, left: usize, right: usize) -> bool {
    let pending = |index: usize| {
        history
            .window()
            .get(index)
            .is_some_and(|id| history.is_pending(*id))
    };
    pending(left) == pending(right)
}

/// The group run starting at `start`: matching blocks with one bucket, and
/// any `through` blocks between them. A run never ends on a `through` block.
fn matching_group_run<'a>(
    history: &BlockHistory,
    groups: &'a [TranscriptGroupSpec],
    start: usize,
) -> Option<(&'a TranscriptGroupSpec, String, usize)> {
    groups.iter().find_map(|spec| {
        if !selector_matches(history, spec, start) {
            return None;
        }
        let bucket = group_bucket(history, spec, start).unwrap_or_else(|| spec.name.clone());
        let mut matched = 1;
        let mut end = start + 1;
        let mut probe = start + 1;
        while probe < history.window().len() && same_side_of_pending(history, start, probe) {
            if selector_matches(history, spec, probe)
                && group_bucket(history, spec, probe).unwrap_or_else(|| spec.name.clone()) == bucket
            {
                matched += 1;
                probe += 1;
                end = probe;
            } else if passes_through(history, spec, probe) {
                probe += 1;
            } else {
                break;
            }
        }
        (matched >= spec.min).then_some((spec, bucket, end))
    })
}

/// Whether `spec` runs through the block at `block_index`.
fn passes_through(history: &BlockHistory, spec: &TranscriptGroupSpec, block_index: usize) -> bool {
    spec.through
        .iter()
        .any(|selector| block_matches(history, selector, block_index))
}

fn selector_matches(
    history: &BlockHistory,
    spec: &TranscriptGroupSpec,
    block_index: usize,
) -> bool {
    block_matches(history, &spec.selector, block_index)
}

fn block_matches(
    history: &BlockHistory,
    selector: &smelt_core::lua::TranscriptGroupSelector,
    block_index: usize,
) -> bool {
    let Some(id) = history.window().get(block_index).copied() else {
        return false;
    };
    if selector
        .kind
        .as_deref()
        .is_some_and(|kind| history.block_kind(id) != Some(kind))
    {
        return false;
    }
    if selector
        .name
        .as_deref()
        .is_some_and(|name| history.tool_name(id) != Some(name))
    {
        return false;
    }
    if !selector.names.is_empty()
        && history
            .tool_name(id)
            .is_none_or(|name| !selector.names.iter().any(|candidate| candidate == name))
    {
        return false;
    }
    if let Some(terminal) = selector.terminal {
        let terminal_state = history.tool_status(id).is_some_and(|status| {
            matches!(
                status,
                smelt_core::ToolStatus::Ok
                    | smelt_core::ToolStatus::Err
                    | smelt_core::ToolStatus::Denied
            )
        });
        if terminal_state != terminal {
            return false;
        }
    }
    for field in &selector.fields {
        if block_field(history, block_index, &field.field).as_deref() != Some(field.value.as_str())
        {
            return false;
        }
    }
    true
}

fn group_bucket(
    history: &BlockHistory,
    spec: &TranscriptGroupSpec,
    block_index: usize,
) -> Option<String> {
    let bucket = spec.bucket.as_ref()?;
    let values: Vec<_> = bucket
        .fields
        .iter()
        .map(|field| block_field(history, block_index, field).unwrap_or_default())
        .collect();
    Some(values.join("\u{1f}"))
}

fn block_field(history: &BlockHistory, block_index: usize, field: &str) -> Option<String> {
    let id = history.window().get(block_index).copied()?;
    match field {
        "kind" => history.block_kind(id).map(str::to_string),
        "name" => history.tool_name(id).map(str::to_string),
        "status" if history.is_tool_draft(id) => Some("drafting".to_string()),
        "status" => history
            .tool_status(id)
            .map(|status| status.label().to_string()),
        field => match field.strip_prefix("args.") {
            Some(arg) => history.arg_field(id, arg).map(json_bucket_value),
            None => history.delivery_event(id)?.field_value(field),
        },
    }
}

fn json_bucket_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
fn tool_name(block: &smelt_transcript::transcript_model::Block) -> Option<&str> {
    match block {
        smelt_transcript::transcript_model::Block::ToolDraft(draft) => Some(&draft.name),
        smelt_transcript::transcript_model::Block::ToolCall { name, .. } => Some(name),
        _ => None,
    }
}

#[cfg(test)]
fn block_kind(block: &smelt_transcript::transcript_model::Block) -> &'static str {
    block.kind()
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_transcript::content::stream_parser::{StreamParser, ToolStart};
    use smelt_transcript::transcript_model::{
        Block, BlockHistory, ToolOutput, ToolState, ToolStateMutation, ToolStatus,
        TranscriptBlockRecord,
    };

    #[test]
    fn a_delivery_takes_the_view_state_of_its_event_then_of_its_kind() {
        let lua = Lua::new();
        lua.load(
            r#"smelt = { settings = { transcript = { view = {
                blocks = { delivery = "expanded" },
                events = { agent_message = "collapsed" },
            } } } }"#,
        )
        .exec()
        .unwrap();
        let mut policy = TranscriptDefaultViewPolicy::default();
        policy
            .apply_view_settings(&transcript_settings(&lua).unwrap().unwrap())
            .unwrap();
        let delivery = |event| Block::Delivery {
            text: String::new(),
            event,
            body: None,
        };
        let message = protocol::DeliveryEvent::AgentMessage { from: "w".into() };
        let monitor = protocol::DeliveryEvent::MonitorEvent {
            process_id: "b1".into(),
            name: "log".into(),
        };
        let process =
            protocol::DeliveryEvent::process_ended("1", Some(0), protocol::JobTermination::Exited);
        for (event, state) in [
            (message, ViewState::Collapsed),
            (monitor, ViewState::Expanded),
            (process, ViewState::Collapsed),
        ] {
            assert_eq!(policy.block_default_view_state(&delivery(event)), state);
        }
    }

    fn policy_from_config(config: &str) -> TranscriptDefaultViewPolicy {
        let runtime = smelt_core::lua::runtime::LuaRuntime::new();
        runtime.lua.load(config).exec().unwrap();
        TranscriptDefaultViewPolicy::from_lua(&runtime)
    }

    fn tool_call(name: &str) -> Block {
        Block::ToolCall {
            call_id: format!("call-{name}"),
            name: name.into(),
            summary: protocol::StyledLines::default(),
            args: HashMap::new().into(),
        }
    }

    fn thinking() -> Block {
        Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "next step".into(),
        }
    }

    #[test]
    fn presets_set_the_view_of_blocks_and_view_settings_apply_on_top() {
        use ViewState::{Collapsed, Expanded, Hidden, Peek};
        for (preset, thinking_state, bash, read_file, write_file, collapsed, peeked) in [
            (
                "condensed",
                Hidden,
                Collapsed,
                Collapsed,
                Collapsed,
                Collapsed,
                Collapsed,
            ),
            ("default", Peek, Peek, Collapsed, Expanded, Collapsed, Peek),
            (
                "full", Expanded, Expanded, Collapsed, Expanded, Collapsed, Expanded,
            ),
        ] {
            let policy = policy_from_config(&format!(
                r#"smelt.transcript.register_tool("collapsed", {{ default_view = "collapsed" }})
                smelt.transcript.register_tool("peeked", {{ default_view = "peek" }})
                smelt.settings = {{ transcript = {{
                    preset = "{preset}", view = {{ tools = {{ grep = "peek" }} }},
                }} }}"#
            ));
            assert_eq!(policy.block_default_view_state(&thinking()), thinking_state);
            for (tool, state) in [
                ("bash", bash),
                ("read_file", read_file),
                ("write_file", write_file),
                ("collapsed", collapsed),
                ("peeked", peeked),
                ("grep", Peek),
            ] {
                assert_eq!(
                    policy.block_default_view_state(&tool_call(tool)),
                    state,
                    "{tool} with {preset}"
                );
            }
        }
    }

    #[test]
    fn tools_of_an_agent_provider_take_the_views_declared_for_its_agent() {
        let policy = policy_from_config(
            r#"smelt.provider.register("work", { type = "claude-code" })
            smelt.transcript.register_tool("claude-code/Agent", { default_view = "collapsed" })"#,
        );
        for (tool, state) in [
            ("claude-code/Agent", ViewState::Collapsed),
            ("work/Agent", ViewState::Collapsed),
            ("other/Agent", ViewState::Expanded),
        ] {
            assert_eq!(
                policy.block_default_view_state(&tool_call(tool)),
                state,
                "{tool}"
            );
        }
    }

    #[test]
    fn default_view_policy_peeks_thinking_blocks() {
        let policy = TranscriptDefaultViewPolicy::default();
        assert_eq!(
            policy.block_default_view_state(&Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                kind: protocol::ReasoningKind::Raw,
                content: "preview".into(),
            }),
            ViewState::Peek
        );
        assert_eq!(
            policy.block_default_view_state(&Block::Compacted {
                summary: "checkpoint".into(),
                kept: Vec::new(),
            }),
            ViewState::Collapsed
        );
        assert_eq!(
            policy.block_default_view_state(&Block::CompactionPreview {
                summary: "streaming".into(),
            }),
            ViewState::Peek
        );
        assert_eq!(
            policy.block_default_view_state(&Block::Text {
                content: "shown".into()
            }),
            ViewState::Expanded
        );
        for tool in [
            "load_skill",
            "read_file",
            "grep",
            "glob",
            "web_fetch",
            "enter_worktree",
        ] {
            assert_eq!(
                policy.block_default_view_state(&Block::ToolCall {
                    call_id: format!("call-{tool}"),
                    name: tool.into(),
                    summary: protocol::StyledLines::default(),
                    args: HashMap::new().into(),
                }),
                ViewState::Collapsed
            );
        }
        for tool in ["write_file", "edit_file", "edit_notebook"] {
            assert_eq!(
                policy.block_default_view_state(&Block::ToolCall {
                    call_id: format!("call-{tool}"),
                    name: tool.into(),
                    summary: protocol::StyledLines::default(),
                    args: HashMap::new().into(),
                }),
                ViewState::Expanded
            );
        }
    }

    #[test]
    fn default_view_policy_specific_tool_overrides_block_kind() {
        let mut policy = TranscriptDefaultViewPolicy::default();
        policy
            .block_kinds
            .insert("tool".to_string(), ViewState::Collapsed);
        policy
            .tools
            .insert("read_file".to_string(), ViewState::Expanded);

        assert_eq!(
            policy.block_default_view_state(&Block::ToolCall {
                call_id: "call".into(),
                name: "read_file".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            }),
            ViewState::Expanded
        );
    }

    #[test]
    fn pending_deliveries_group_apart_from_joined_ones() {
        let process = |id: &str| Block::Delivery {
            text: format!("Background process {id} finished successfully."),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                id,
                Some(0),
                protocol::JobTermination::Exited,
            ),
        };
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(process("1"));
        transcript.push(process("2"));
        transcript.set_pending([process("3"), process("4")]);
        let spec = TranscriptGroupSpec {
            name: "processes".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("delivery".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };

        let plan = TranscriptScene::for_history_with_groups(&transcript.history, &[spec], 1);

        let ranges = plan
            .nodes
            .iter()
            .map(|node| match node {
                RenderNode::Group(group) => group.child_range.clone(),
                RenderNode::Block { block_index, .. } => *block_index..*block_index + 1,
            })
            .collect::<Vec<_>>();
        assert_eq!(ranges, vec![0..2, 2..4]);
    }

    #[test]
    fn delivery_typed_fields_match_selectors_and_buckets() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Delivery {
            text: "Background process 1 finished successfully.".into(),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                "1",
                Some(0),
                protocol::JobTermination::Exited,
            ),
        });
        transcript.push(Block::Delivery {
            text: "Background process 2 finished successfully.".into(),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                "2",
                Some(0),
                protocol::JobTermination::Exited,
            ),
        });
        transcript.push(Block::Delivery {
            text: "untyped process status".into(),
            event: protocol::DeliveryEvent::Notice,
            body: None,
        });
        let spec = TranscriptGroupSpec {
            name: "background-processes".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("delivery".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: vec![smelt_core::lua::TranscriptGroupFieldMatch {
                    field: "event".into(),
                    value: "process_ended".into(),
                }],
            },
            bucket: Some(smelt_core::lua::TranscriptGroupBucket {
                fields: vec!["exit_code".into()],
            }),
        };

        let plan = TranscriptScene::for_history_with_groups(&transcript.history, &[spec], 1);

        assert_eq!(plan.nodes.len(), 2);
        assert!(matches!(
            &plan.nodes[0],
            RenderNode::Group(group) if group.name == "background-processes" && group.bucket == "0" && group.child_range == (0..2)
        ));
        assert!(matches!(
            plan.nodes[1],
            RenderNode::Block { block_index: 2, .. }
        ));
    }

    #[test]
    fn tool_name_sets_group_mixed_adjacent_tools() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for name in ["read_file", "grep", "outline", "edit_file"] {
            transcript.push(Block::ToolCall {
                call_id: format!("call-{name}"),
                name: name.into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            });
        }
        let spec = TranscriptGroupSpec {
            name: "explore".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Collapsed),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("tool".into()),
                name: None,
                names: vec!["read_file".into(), "grep".into(), "outline".into()],
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };

        let plan = TranscriptScene::for_history_with_groups(&transcript.history, &[spec], 1);

        assert!(matches!(
            plan.nodes.as_slice(),
            [RenderNode::Group(group), RenderNode::Block { block_index: 3, .. }]
                if group.name == "explore" && group.child_range == (0..3)
        ));
    }

    #[test]
    fn group_runs_through_listed_kinds_between_matching_blocks() {
        let bash = |call_id: &str| Block::ToolCall {
            call_id: call_id.into(),
            name: "bash".into(),
            summary: protocol::StyledLines::default(),
            args: HashMap::new().into(),
        };
        let thinking = || Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: "next step".into(),
            kind: Default::default(),
        };
        let spec = TranscriptGroupSpec {
            name: "execute".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: vec![smelt_core::lua::TranscriptGroupSelector {
                kind: Some("thinking".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            }],
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: None,
                name: Some("bash".into()),
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };
        let groups = std::slice::from_ref(&spec);
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(bash("call-1"));
        transcript.push(thinking());
        let mut scene = TranscriptScene::for_history_with_groups(&transcript.history, groups, 1);
        assert_eq!(
            scene.len(),
            2,
            "one call and a thinking block form no group"
        );

        transcript.push(bash("call-2"));
        transcript.push(thinking());
        scene.refresh_for_history_with_groups(&transcript.history, groups, 1);

        assert!(matches!(
            scene.nodes.as_slice(),
            [RenderNode::Group(group), RenderNode::Block { block_index: 3, .. }]
                if group.child_range == (0..3)
        ));
        let full = TranscriptScene::for_history_with_groups(&transcript.history, groups, 1);
        assert_eq!(scene.nodes, full.nodes);
    }

    #[test]
    fn loaded_tool_children_group_with_their_metadata() {
        let record =
            |call_id: &str, path: &str, status: ToolStatus, is_error: bool| TranscriptBlockRecord {
                block: Block::ToolCall {
                    call_id: call_id.into(),
                    name: "read_file".into(),
                    summary: protocol::StyledLines::from_plain(format!("read {path}")),
                    args: HashMap::from([(
                        "file_path".to_string(),
                        serde_json::Value::String(path.to_string()),
                    )])
                    .into(),
                },
                content_hash: 0,
                origin: None,
                tool_state: Some(ToolState {
                    status,
                    elapsed: None,
                    called_at_ms: Some(1_234),
                    elapsed_active: false,
                    output: Some(Box::new(ToolOutput {
                        content: "first\nsecond".into(),
                        is_error,
                        metadata: None,
                        content_fields: Vec::new(),
                    })),
                    user_message: None,
                    preview_output: None,
                    in_background: false,
                    background_outcome: None,
                }),
                tool_render_revision: 7,
            };
        let history = BlockHistory::from_block_records(vec![
            record("call-1", "/tmp/first.rs", ToolStatus::Err, true),
            record("call-2", "/tmp/second.rs", ToolStatus::Ok, false),
        ]);
        let spec = TranscriptGroupSpec {
            name: "explore".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Collapsed),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("tool".into()),
                name: Some("read_file".into()),
                names: Vec::new(),
                terminal: Some(true),
                fields: Vec::new(),
            },
            bucket: None,
        };

        let scene = TranscriptScene::for_history_with_groups(&history, &[spec], 1);
        let RenderNode::Group(group) = &scene.nodes[0] else {
            panic!("loaded tools did not form a group");
        };

        assert_eq!(group.child_range, 0..2);
        assert_eq!(
            group.children[0].metadata.name.as_deref(),
            Some("read_file")
        );
        assert_eq!(group.children[0].metadata.status, Some("err"));
        assert_eq!(
            group.children[0].metadata.summary_text.as_deref(),
            Some("read /tmp/first.rs")
        );
        assert_eq!(group.children[0].metadata.called_at_ms, Some(1_234));
        assert_eq!(
            group.children[0]
                .metadata
                .args
                .as_ref()
                .and_then(|args| args.get("file_path")),
            Some(&serde_json::Value::String("/tmp/first.rs".into()))
        );
        assert_eq!(group.children[0].metadata.output.content_lines, Some(2));
        assert_eq!(group.children[0].metadata.output.is_error, Some(true));
        assert_eq!(group.children[1].metadata.status, Some("ok"));
    }

    #[test]
    fn lower_priority_group_can_match_when_higher_priority_run_is_below_min() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "second".into(),
        });

        let high_min = TranscriptGroupSpec {
            name: "high-min".into(),
            priority: 10,
            registration_order: 0,
            min: 3,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("assistant".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };
        let low_min = TranscriptGroupSpec {
            name: "low-min".into(),
            priority: 0,
            registration_order: 1,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("assistant".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };

        let plan =
            TranscriptScene::for_history_with_groups(&transcript.history, &[high_min, low_min], 1);

        assert!(matches!(
            plan.nodes.as_slice(),
            [RenderNode::Group(group)] if group.name == "low-min" && group.child_range == (0..2)
        ));
    }

    #[test]
    fn ungrouped_plan_extends_for_append_without_pruning() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "second".into(),
        });
        transcript.history.clear_record_changes();
        let mut plan = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);
        let initial_order_generation = plan.history_order_generation;

        transcript.push(Block::Text {
            content: "third".into(),
        });
        let appended = *transcript.history.window().last().unwrap();
        transcript.history.clear_record_changes();
        let refresh = plan.refresh_for_history_with_groups(&transcript.history, &[], 0);

        assert!(!refresh.prune_required);
        assert_ne!(plan.history_order_generation, initial_order_generation);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan.index_for_block(appended), Some(2));
        assert!(matches!(
            plan.nodes[2],
            RenderNode::Block {
                id,
                block_index: 2
            } if id == appended
        ));
    }

    #[test]
    fn incremental_refresh_drops_block_removed_after_append() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for content in ["first", "second", "third"] {
            transcript.push(Block::Text {
                content: content.into(),
            });
        }
        let removed = transcript.history.window()[1];
        let mut plan = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);

        transcript.push(Block::Text {
            content: "fourth".into(),
        });
        assert!(transcript.remove_block(removed));
        plan.refresh_for_history_with_groups(&transcript.history, &[], 0);

        let node_blocks: Vec<BlockId> = plan.nodes.iter().flat_map(RenderNode::block_ids).collect();
        assert_eq!(node_blocks, transcript.history.window());
        assert_eq!(plan.index_for_block(removed), None);
    }

    #[test]
    fn content_patch_refresh_preserves_append_ranges() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::User {
            text: "continue".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        let mut parser = StreamParser::new();
        parser.append_streaming_text(&mut transcript.history, "first line\n");
        let id = *transcript.history.window().last().unwrap();
        let initial_len = match transcript.history.block(id).unwrap() {
            Block::Text { content } => content.len(),
            block => panic!("expected streaming text, got {block:?}"),
        };
        let mut plan = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);

        parser.append_streaming_text(&mut transcript.history, "second line\n");
        let final_len = match transcript.history.block(id).unwrap() {
            Block::Text { content } => content.len(),
            block => panic!("expected streaming text, got {block:?}"),
        };
        let refresh = plan.refresh_for_history_with_groups(&transcript.history, &[], 0);

        assert!(!refresh.structure_changed);
        assert_eq!(refresh.changed_blocks, HashSet::from([id]));
        let appends = refresh.appended_ranges.get(&id).expect("append ranges");
        assert_eq!(appends.len(), 1);
        assert_eq!(appends[0].channel, ContentChannel::Primary);
        assert_eq!(appends[0].byte_range, initial_len..final_len);
        assert_eq!(
            appends[0].content_id,
            transcript
                .history
                .content(id, ContentChannel::Primary)
                .expect("primary content")
                .id()
        );
    }

    #[test]
    fn animation_patch_advances_history_without_invalidating_scene() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        let mut parser = StreamParser::new();
        parser.start_tool(
            &mut transcript.history,
            ToolStart {
                invocation_id: protocol::InvocationId::new(1),
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("echo hi"),
                args: HashMap::new(),
                preview_output: None,
                called_at_ms: 0,
            },
            std::time::Instant::now(),
        );
        let id = transcript.history.window()[0];
        let mut scene = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);
        let scene_revision = scene.revision;
        let patch_revision = scene.history_patch_revision;

        assert!(transcript.history.apply_tool_state_mutation(
            id,
            ToolStateMutation::SyncElapsed(std::time::Duration::from_millis(250)),
        ));
        let refresh = scene.refresh_for_history_with_groups(&transcript.history, &[], 0);

        assert!(scene.history_patch_revision > patch_revision);
        assert_eq!(
            scene.history_patch_revision,
            transcript.history.patch_revision()
        );
        assert_eq!(scene.history_generation, transcript.history.generation());
        assert_eq!(scene.revision, scene_revision);
        assert!(refresh.changed_blocks.is_empty());
        assert!(refresh.appended_ranges.is_empty());
        assert!(!refresh.structure_changed);
        assert!(!refresh.prune_required);
    }

    #[test]
    fn ungrouped_plan_reuses_structure_for_content_update() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        let id = *transcript.history.window().last().unwrap();
        transcript.push(Block::Text {
            content: "second".into(),
        });
        let mut plan = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);
        let initial_order_generation = plan.history_order_generation;
        let initial_revision = plan.revision;

        transcript.history.rewrite(
            id,
            Block::Text {
                content: "changed".into(),
            },
        );
        let refresh = plan.refresh_for_history_with_groups(&transcript.history, &[], 0);

        assert!(!refresh.prune_required);
        assert_eq!(plan.history_order_generation, initial_order_generation);
        assert_eq!(plan.len(), 2);
        assert_ne!(plan.revision, initial_revision);
        assert_eq!(plan.index_for_block(id), Some(0));
    }

    #[test]
    fn grouped_child_payload_append_isolated_from_siblings_and_group_presentation() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        let mut parser = StreamParser::new();
        let first_invocation = protocol::InvocationId::new(1);
        let second_invocation = protocol::InvocationId::new(2);
        for (invocation_id, call_id) in
            [(first_invocation, "call-1"), (second_invocation, "call-2")]
        {
            parser.start_tool(
                &mut transcript.history,
                ToolStart {
                    invocation_id,
                    call_id: call_id.into(),
                    name: "bash".into(),
                    summary: protocol::StyledLines::from_plain(call_id),
                    args: HashMap::new(),
                    preview_output: None,
                    called_at_ms: 0,
                },
                std::time::Instant::now(),
            );
            parser.append_active_output_line(
                &mut transcript.history,
                invocation_id,
                "seed\n".into(),
            );
        }
        let spec = TranscriptGroupSpec {
            name: "terminal-tools".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("tool".into()),
                name: Some("bash".into()),
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };
        let mut scene = TranscriptScene::for_history_with_groups(
            &transcript.history,
            std::slice::from_ref(&spec),
            1,
        );
        let initial_group = match &scene.nodes[0] {
            RenderNode::Group(group) => group.as_ref().clone(),
            node => panic!("expected group, got {node:?}"),
        };

        parser.append_active_output_line(
            &mut transcript.history,
            first_invocation,
            "continuation\n".into(),
        );
        let refresh = scene.refresh_for_history_with_groups(
            &transcript.history,
            std::slice::from_ref(&spec),
            1,
        );
        let appended_group = match &scene.nodes[0] {
            RenderNode::Group(group) => group.as_ref(),
            node => panic!("expected group, got {node:?}"),
        };

        assert!(!refresh.structure_changed);
        assert_eq!(appended_group.id, initial_group.id);
        assert_eq!(
            appended_group.presentation_revision,
            initial_group.presentation_revision
        );
        assert_eq!(appended_group.child_range, initial_group.child_range);
        assert_eq!(
            appended_group.child_ids().collect::<Vec<_>>(),
            initial_group.child_ids().collect::<Vec<_>>()
        );
        assert_eq!(
            refresh.appended_ranges.keys().copied().collect::<Vec<_>>(),
            vec![initial_group.children[0].id]
        );
        assert_eq!(appended_group.children[0], initial_group.children[0]);
        assert_eq!(appended_group.children[1], initial_group.children[1]);

        let before_status = appended_group.clone();
        parser.set_active_status(
            &mut transcript.history,
            first_invocation,
            ToolStatus::Ok,
            std::time::Instant::now(),
        );
        let refresh = scene.refresh_for_history_with_groups(
            &transcript.history,
            std::slice::from_ref(&spec),
            1,
        );
        let finished_group = match &scene.nodes[0] {
            RenderNode::Group(group) => group.as_ref(),
            node => panic!("expected group, got {node:?}"),
        };

        assert!(!refresh.structure_changed);
        assert_eq!(finished_group.id, initial_group.id);
        assert_ne!(
            finished_group.presentation_revision,
            before_status.presentation_revision
        );
        assert_ne!(
            finished_group.children[0].metadata,
            before_status.children[0].metadata
        );
        assert_eq!(finished_group.children[1], before_status.children[1]);
    }

    #[test]
    fn grouped_plan_rebuilds_on_append() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "second".into(),
        });
        let spec = TranscriptGroupSpec {
            name: "assistant-blocks".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("assistant".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };
        let mut plan = TranscriptScene::for_history_with_groups(
            &transcript.history,
            std::slice::from_ref(&spec),
            1,
        );

        transcript.push(Block::Text {
            content: "third".into(),
        });
        let refresh = plan.refresh_for_history_with_groups(&transcript.history, &[spec], 1);

        assert!(refresh.prune_required);
        assert!(
            matches!(plan.nodes.as_slice(), [RenderNode::Group(group)] if group.child_range == (0..3))
        );
    }

    fn assistant_blocks_spec() -> TranscriptGroupSpec {
        TranscriptGroupSpec {
            name: "assistant-blocks".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("assistant".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        }
    }

    fn user_block(text: &str) -> Block {
        Block::User {
            text: text.into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }
    }

    #[test]
    fn suffix_change_with_append_keeps_the_unchanged_prefix() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for index in 0..4 {
            transcript.push(user_block(&format!("prompt {index}")));
        }
        let last = *transcript.history.window().last().unwrap();
        let mut scene = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);
        let revision = scene.revision;

        transcript.history.rewrite(last, user_block("committed"));
        transcript.push(user_block("next"));
        let refresh = scene.refresh_for_history_with_groups(&transcript.history, &[], 0);

        assert!(refresh.structure_changed);
        assert_eq!(scene.stable_prefix(), Some((3, revision)));
        let full = TranscriptScene::for_history_with_groups(&transcript.history, &[], 0);
        assert_eq!(scene.nodes, full.nodes);
    }

    #[test]
    fn suffix_change_that_splits_a_group_rebuilds_from_the_group_start() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(user_block("prompt"));
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "second".into(),
        });
        let second = *transcript.history.window().last().unwrap();
        let spec = assistant_blocks_spec();
        let groups = std::slice::from_ref(&spec);
        let mut scene = TranscriptScene::for_history_with_groups(&transcript.history, groups, 1);
        assert!(matches!(
            scene.nodes.as_slice(),
            [RenderNode::Block { .. }, RenderNode::Group(_)]
        ));
        let revision = scene.revision;

        transcript.history.rewrite(second, user_block("split"));
        transcript.push(Block::Text {
            content: "third".into(),
        });
        scene.refresh_for_history_with_groups(&transcript.history, groups, 1);

        assert_eq!(scene.stable_prefix(), Some((1, revision)));
        let full = TranscriptScene::for_history_with_groups(&transcript.history, groups, 1);
        assert_eq!(scene.nodes, full.nodes);
        assert_eq!(scene.len(), 4);
    }

    #[test]
    fn disabling_groups_rebuilds_grouped_plan_as_blocks() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "second".into(),
        });
        let spec = TranscriptGroupSpec {
            name: "assistant-blocks".into(),
            priority: 0,
            registration_order: 0,
            min: 2,
            default_view: Some(ViewState::Expanded),
            through: Vec::new(),
            selector: smelt_core::lua::TranscriptGroupSelector {
                kind: Some("assistant".into()),
                name: None,
                names: Vec::new(),
                terminal: None,
                fields: Vec::new(),
            },
            bucket: None,
        };
        let mut plan = TranscriptScene::for_history_with_groups(
            &transcript.history,
            std::slice::from_ref(&spec),
            1,
        );

        let refresh = plan.refresh_for_history_with_groups(&transcript.history, &[], 2);

        assert!(refresh.prune_required);
        assert!(matches!(
            plan.nodes.as_slice(),
            [
                RenderNode::Block { block_index: 0, .. },
                RenderNode::Block { block_index: 1, .. }
            ]
        ));
    }

    #[test]
    fn default_view_policy_group_setting_overrides_registration_default() {
        let mut policy = TranscriptDefaultViewPolicy::default();
        policy
            .groups
            .insert("tools".to_string(), Some(ViewState::Expanded));
        let transcript = smelt_transcript::content::transcript::Transcript::new();
        let node = RenderNode::Group(Box::new(RenderGroupNode {
            id: 1,
            name: "tools".into(),
            bucket: "tools".into(),
            child_range: 0..0,
            children: Vec::new(),
            presentation_revision: 0,
            default_view_state: ViewState::Collapsed,
        }));

        assert_eq!(
            policy.node_default_view_state(&transcript.history, &node),
            ViewState::Expanded
        );
    }
}
