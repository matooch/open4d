//! Our own dock model: panels in named areas with tabs (docs/specs/UI.md §2).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Area {
    Top,
    Left,
    RightTop,
    RightBottom,
    Bottom,
    Center,
    LowerRight,
}

impl Area {
    pub const ALL: [Area; 7] = [
        Area::Top,
        Area::Left,
        Area::RightTop,
        Area::RightBottom,
        Area::Bottom,
        Area::Center,
        Area::LowerRight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Area::Top => "top",
            Area::Left => "left",
            Area::RightTop => "right top",
            Area::RightBottom => "right bottom",
            Area::Bottom => "bottom",
            Area::Center => "centre",
            Area::LowerRight => "below attributes",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Panel {
    CommandBar,
    ToolPalette,
    Viewport,
    ObjectTree,
    Attributes,
    Timeline,
    Coordinates,
    Script,
    NodeEditor,
    History,
    Console,
    Layers,
    ContentBrowser,
    WeightManager,
    DopeSheet,
    ValueGraph,
    Materials,
    Preferences,
    KeyMap,
    DynamicsSettings,
    RenderSettings,
    PictureViewer,
    InteractiveRender,
    UvEditor,
}

impl Panel {
    /// Every panel, in Window menu order.
    pub const ALL: [Panel; 23] = [
        Panel::CommandBar,
        Panel::ToolPalette,
        Panel::Viewport,
        Panel::ObjectTree,
        Panel::Attributes,
        Panel::Timeline,
        Panel::Coordinates,
        Panel::Script,
        Panel::NodeEditor,
        Panel::History,
        Panel::Console,
        Panel::Layers,
        Panel::ContentBrowser,
        Panel::WeightManager,
        Panel::DopeSheet,
        Panel::ValueGraph,
        Panel::Materials,
        Panel::Preferences,
        Panel::KeyMap,
        Panel::DynamicsSettings,
        Panel::RenderSettings,
        Panel::PictureViewer,
        Panel::UvEditor,
    ];

    /// The panels `Dock::default()` opens; the others open from the Window menu.
    pub const DEFAULT: [Panel; 10] = [
        Panel::CommandBar,
        Panel::ToolPalette,
        Panel::Viewport,
        Panel::ObjectTree,
        Panel::Attributes,
        Panel::Timeline,
        Panel::DopeSheet,
        Panel::ValueGraph,
        Panel::Coordinates,
        Panel::Materials,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Panel::CommandBar => "Command bar",
            Panel::ToolPalette => "Tools",
            Panel::Viewport => "Viewport",
            Panel::ObjectTree => "Objects",
            Panel::Attributes => "Attributes",
            Panel::Timeline => "Timeline",
            Panel::Coordinates => "Coordinates",
            Panel::Script => "Script Manager",
            Panel::NodeEditor => "Node Editor",
            Panel::History => "History",
            Panel::Console => "Console",
            Panel::Layers => "Layers",
            Panel::ContentBrowser => "Content Browser",
            Panel::WeightManager => "Weight Manager",
            Panel::DopeSheet => "Dope Sheet",
            Panel::ValueGraph => "Value Graph",
            Panel::Materials => "Materials",
            Panel::Preferences => "Preferences",
            Panel::KeyMap => "Key map",
            Panel::DynamicsSettings => "Dynamics Settings",
            Panel::RenderSettings => "Render Settings",
            Panel::PictureViewer => "Picture Viewer",
            Panel::InteractiveRender => "Interactive Render",
            Panel::UvEditor => "UV Editor",
        }
    }

    pub(crate) fn animation_tab(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Panel::Timeline => Some((
                "clock",
                "Timeline",
                "Scrub frames and manage the playback range and markers",
            )),
            Panel::DopeSheet => Some((
                "key",
                "Dope Sheet",
                "Select and retime keys across animation tracks",
            )),
            Panel::ValueGraph => Some((
                "graph_node",
                "F-Curve",
                "Edit values, speeds and tangents across frames",
            )),
            _ => None,
        }
    }

    pub fn default_area(self) -> Area {
        match self {
            Panel::CommandBar => Area::Top,
            Panel::ToolPalette => Area::Left,
            Panel::Viewport => Area::Center,
            Panel::ObjectTree => Area::RightTop,
            Panel::Attributes => Area::RightBottom,
            Panel::Timeline => Area::Bottom,
            Panel::Coordinates => Area::Bottom,
            Panel::Script => Area::Bottom,
            Panel::NodeEditor => Area::Center,
            Panel::History => Area::RightBottom,
            Panel::Console => Area::Bottom,
            Panel::Layers => Area::RightBottom,
            Panel::ContentBrowser => Area::RightBottom,
            Panel::WeightManager => Area::RightBottom,
            Panel::Materials => Area::Bottom,
            Panel::RenderSettings | Panel::DynamicsSettings => Area::RightBottom,
            Panel::Preferences | Panel::KeyMap => Area::Center,
            Panel::PictureViewer => Area::Center,
            Panel::InteractiveRender => Area::Center,
            Panel::UvEditor => Area::Center,
            Panel::DopeSheet | Panel::ValueGraph => Area::Bottom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Left,
    Right,
    Above,
    Below,
}

impl Edge {
    pub(crate) fn horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    fn before(self) -> bool {
        matches!(self, Self::Left | Self::Above)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Split {
    pub horizontal: bool,
    pub fraction: f32,
    pub children: [AreaState; 2],
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct AreaState {
    pub tabs: Vec<Panel>,
    pub active: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<Box<Split>>,
}

impl AreaState {
    fn single(panel: Panel) -> Self {
        Self {
            tabs: vec![panel],
            ..Self::default()
        }
    }

    fn primary(&self) -> &Self {
        self.split
            .as_ref()
            .map_or(self, |split| split.children[0].primary())
    }

    fn primary_mut(&mut self) -> &mut Self {
        match self {
            Self {
                split: Some(split), ..
            } => split.children[0].primary_mut(),
            leaf => leaf,
        }
    }

    fn group(&self, panel: Panel) -> Option<&Self> {
        match &self.split {
            Some(split) => split.children.iter().find_map(|child| child.group(panel)),
            None => self.tabs.contains(&panel).then_some(self),
        }
    }

    fn group_mut(&mut self, panel: Panel) -> Option<&mut Self> {
        match self {
            Self {
                split: Some(split), ..
            } => split
                .children
                .iter_mut()
                .find_map(|child| child.group_mut(panel)),
            leaf => leaf.tabs.contains(&panel).then_some(leaf),
        }
    }

    fn valid(&self, seen: &mut std::collections::BTreeSet<Panel>) -> bool {
        match &self.split {
            Some(split) => {
                self.tabs.is_empty()
                    && self.active == 0
                    && (0.0..1.0).contains(&split.fraction)
                    && split
                        .children
                        .iter()
                        .all(|child| !child.primary().tabs.is_empty() && child.valid(seen))
            }
            None => {
                self.active <= self.tabs.len().saturating_sub(1)
                    && self.tabs.iter().all(|&panel| seen.insert(panel))
            }
        }
    }

    fn close(&mut self, panel: Panel) {
        if let Some(split) = &mut self.split {
            for child in &mut split.children {
                child.close(panel);
            }
            if let Some(empty) = split
                .children
                .iter()
                .position(|child| child.primary().tabs.is_empty())
            {
                *self = std::mem::take(&mut split.children[1 - empty]);
            }
            return;
        }
        let current = self.tabs.get(self.active).copied();
        self.tabs.retain(|p| *p != panel);
        self.active = current
            .and_then(|p| self.tabs.iter().position(|tab| *tab == p))
            .unwrap_or_else(|| self.active.min(self.tabs.len().saturating_sub(1)));
    }

    fn push(&mut self, panel: Panel) {
        self.tabs.push(panel);
        self.active = self.tabs.len() - 1;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dock {
    #[serde(deserialize_with = "read_areas")]
    areas: [AreaState; 7],
}

fn read_areas<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[AreaState; 7], D::Error> {
    let mut areas = Vec::<AreaState>::deserialize(d)?;
    if areas.len() == 6 {
        areas.push(AreaState::default());
    }
    areas
        .try_into()
        .map_err(|_| serde::de::Error::custom("invalid number of dock areas"))
}

impl Default for Dock {
    fn default() -> Self {
        let mut d = Dock {
            areas: Default::default(),
        };
        for p in Panel::DEFAULT {
            d.areas[p.default_area() as usize].tabs.push(p);
        }
        d
    }
}

impl Dock {
    /// A dock with exactly the listed tabs per area (the first tab of each is shown); areas
    /// not listed are empty. A panel listed twice keeps its first place.
    pub fn arranged(areas: &[(Area, &[Panel])]) -> Dock {
        let mut d = Dock {
            areas: Default::default(),
        };
        for (area, tabs) in areas {
            for p in *tabs {
                if d.area_of(*p).is_none() {
                    d.areas[*area as usize].tabs.push(*p);
                }
            }
        }
        d
    }

    /// True if no panel appears twice and every active index is in range (a loaded dock
    /// must satisfy this; the editing methods keep it).
    pub fn is_valid(&self) -> bool {
        let mut seen = std::collections::BTreeSet::new();
        self.areas.iter().all(|area| area.valid(&mut seen))
    }

    pub(crate) fn root(&self, area: Area) -> &AreaState {
        &self.areas[area as usize]
    }

    pub fn tabs(&self, area: Area) -> &[Panel] {
        &self.root(area).primary().tabs
    }

    pub fn active(&self, area: Area) -> Option<Panel> {
        let group = self.root(area).primary();
        group.tabs.get(group.active).copied()
    }

    pub fn area_of(&self, panel: Panel) -> Option<Area> {
        Area::ALL
            .into_iter()
            .find(|&area| self.root(area).group(panel).is_some())
    }

    pub fn is_visible(&self, panel: Panel) -> bool {
        self.area_of(panel)
            .and_then(|area| self.root(area).group(panel))
            .is_some_and(|group| group.tabs.get(group.active) == Some(&panel))
    }

    pub fn set_active(&mut self, area: Area, index: usize) {
        let group = self.areas[area as usize].primary_mut();
        if index < group.tabs.len() {
            group.active = index;
        }
    }

    pub(crate) fn resize(&mut self, area: Area, path: &[usize], fraction: f32) {
        let mut node = &mut self.areas[area as usize];
        for &step in path {
            let Some(split) = &mut node.split else { return };
            node = &mut split.children[step];
        }
        if let Some(split) = &mut node.split {
            split.fraction = fraction;
        }
    }

    /// Removes a panel and collapses any split made empty by the removal.
    pub fn close(&mut self, panel: Panel) {
        if let Some(area) = self.area_of(panel) {
            self.areas[area as usize].close(panel);
        }
    }

    pub fn move_panel(&mut self, panel: Panel, to: Area) {
        if self.tabs(to).contains(&panel) {
            return;
        }
        self.close(panel);
        self.areas[to as usize].primary_mut().push(panel);
    }

    pub(crate) fn shares_group(&self, panel: Panel, target: Panel) -> bool {
        self.area_of(target)
            .and_then(|area| self.root(area).group(target))
            .is_some_and(|group| group.tabs.contains(&panel))
    }

    pub(crate) fn tab_neighbor(&self, panel: Panel) -> Option<Panel> {
        let group = self.root(self.area_of(panel)?).group(panel)?;
        group.tabs.iter().copied().find(|&tab| tab != panel)
    }

    pub fn tab_with(&mut self, panel: Panel, target: Panel) {
        let Some(area) = self.area_of(target) else {
            return;
        };
        if self.shares_group(panel, target) {
            return;
        }
        self.close(panel);
        if let Some(group) = self.areas[area as usize].group_mut(target) {
            group.push(panel);
        }
    }

    pub(crate) fn split_at(&mut self, panel: Panel, target: Panel, edge: Edge) {
        if panel == target {
            return;
        }
        let Some(area) = self.area_of(target) else {
            return;
        };
        self.close(panel);
        let Some(group) = self.areas[area as usize].group_mut(target) else {
            return;
        };
        let previous = std::mem::take(group);
        let incoming = AreaState::single(panel);
        group.split = Some(Box::new(Split {
            horizontal: edge.horizontal(),
            fraction: if edge.before() { 0.35 } else { 0.65 },
            children: if edge.before() {
                [incoming, previous]
            } else {
                [previous, incoming]
            },
        }));
    }

    /// Opens the panel if it is closed and makes it the shown tab of its group.
    pub fn reveal(&mut self, panel: Panel) {
        self.open(panel);
        if let Some(area) = self.area_of(panel)
            && let Some(group) = self.areas[area as usize].group_mut(panel)
            && let Some(index) = group.tabs.iter().position(|&tab| tab == panel)
        {
            group.active = index;
        }
    }

    /// Reopens a closed panel in its default area.
    pub fn open(&mut self, panel: Panel) {
        if self.area_of(panel).is_none() {
            self.move_panel(panel, panel.default_area());
        }
    }
}

/// A center drop tabs into a group. The closest edge creates an adjacent group.
pub(crate) fn drop_edge(rect: egui::Rect, pointer: egui::Pos2) -> Option<Edge> {
    let band_x = (rect.width() * 0.23).min(46.0);
    let band_y = (rect.height() * 0.23).min(38.0);
    [
        (Edge::Left, (pointer.x - rect.left()) / band_x),
        (Edge::Right, (rect.right() - pointer.x) / band_x),
        (Edge::Above, (pointer.y - rect.top()) / band_y),
        (Edge::Below, (rect.bottom() - pointer.y) / band_y),
    ]
    .into_iter()
    .filter(|(_, distance)| (0.0..=1.0).contains(distance))
    .min_by(|a, b| a.1.total_cmp(&b.1))
    .map(|(edge, _)| edge)
}

pub(crate) fn edge_preview(rect: egui::Rect, edge: Edge) -> egui::Rect {
    let mut preview = rect;
    match edge {
        Edge::Left => preview.max.x -= rect.width() * 0.65,
        Edge::Right => preview.min.x += rect.width() * 0.65,
        Edge::Above => preview.max.y -= rect.height() * 0.65,
        Edge::Below => preview.min.y += rect.height() * 0.65,
    }
    preview
}
