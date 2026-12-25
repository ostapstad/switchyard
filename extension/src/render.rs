// Tinycast UI builders (spec §4–§8): compact constructors for the List/Detail wire
// shapes. Absent fields are omitted from the JSON so frames stay small. The helpers
// are command-agnostic — every view command (models, status, and later monitor,
// basalt-monitor, menu-bar) builds its UI through them.
use serde_json::{json, Map, Value};

// ── Accessories ──────────────────────────────────────────────────────────────

/// Tag accessory: {"type":"tag","text":...,"color":...} (named color or #RRGGBB).
pub fn acc_tag(text: &str, color: &str) -> Value {
    json!({"type": "tag", "text": text, "color": color})
}

// ── Actions ──────────────────────────────────────────────────────────────────

/// Fluent builder for one Action (spec §5). `disabled` is encoded only when true;
/// `submenu`/`section` nest child actions under `group`.
#[derive(Default)]
pub struct Action {
    id: String,
    title: String,
    shortcut: Option<Value>,
    disabled: bool,
    destructive: bool,
    group: Option<Value>,
}

impl Action {
    pub fn new(id: &str, title: &str) -> Self {
        Self { id: id.to_owned(), title: title.to_owned(), ..Default::default() }
    }
    /// role: "destructive".
    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }
    /// disabled: true (absent = enabled).
    pub fn disabled(mut self) -> Self {
        self.disabled = true;
        self
    }
    /// Keyboard shortcut; `key` is a single char or return|tab|space|delete|escape|
    /// up|down|left|right, `modifiers` from command|control|option|shift.
    pub fn shortcut(mut self, key: &str, modifiers: &[&str]) -> Self {
        self.shortcut = Some(json!({"key": key, "modifiers": modifiers}));
        self
    }
    /// Nest child actions as a submenu group.
    pub fn submenu(mut self, children: Vec<Action>) -> Self {
        self.group = Some(json!({"kind": "submenu", "actions": build_actions(children)}));
        self
    }
    /// Nest child actions as a section group.
    pub fn section(mut self, children: Vec<Action>) -> Self {
        self.group = Some(json!({"kind": "section", "actions": build_actions(children)}));
        self
    }
    pub fn build(self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("title".into(), json!(self.title));
        if let Some(s) = self.shortcut {
            m.insert("shortcut".into(), s);
        }
        if self.disabled {
            m.insert("disabled".into(), json!(true));
        }
        if self.destructive {
            m.insert("role".into(), json!("destructive"));
        }
        if let Some(g) = self.group {
            m.insert("group".into(), g);
        }
        Value::Object(m)
    }
}

fn build_actions(actions: Vec<Action>) -> Vec<Value> {
    actions.into_iter().map(|a| a.build()).collect()
}

// ── List ─────────────────────────────────────────────────────────────────────

/// One List Section: title/subtitle optional, items required.
pub fn section(title: Option<&str>, subtitle: Option<&str>, items: Vec<Value>) -> Value {
    let mut m = Map::new();
    if let Some(t) = title {
        m.insert("title".into(), json!(t));
    }
    if let Some(s) = subtitle {
        m.insert("subtitle".into(), json!(s));
    }
    m.insert("items".into(), json!(items));
    Value::Object(m)
}

/// Fluent builder for one List Item (spec §6). `title` is REQUIRED.
#[derive(Default)]
pub struct Item {
    id: String,
    title: String,
    subtitle: Option<String>,
    accessories: Vec<Value>,
    keywords: Vec<String>,
    actions: Vec<Value>,
}

impl Item {
    pub fn new(id: &str, title: &str) -> Self {
        Self { id: id.to_owned(), title: title.to_owned(), ..Default::default() }
    }
    pub fn subtitle(mut self, s: &str) -> Self {
        self.subtitle = Some(s.to_owned());
        self
    }
    pub fn accessory(mut self, a: Value) -> Self {
        self.accessories.push(a);
        self
    }
    pub fn keywords(mut self, ks: &[&str]) -> Self {
        self.keywords = ks.iter().map(|k| k.to_string()).collect();
        self
    }
    pub fn action(mut self, a: Action) -> Self {
        self.actions.push(a.build());
        self
    }
    pub fn build(self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("title".into(), json!(self.title));
        if let Some(s) = self.subtitle {
            m.insert("subtitle".into(), json!(s));
        }
        if !self.accessories.is_empty() {
            m.insert("accessories".into(), json!(self.accessories));
        }
        if !self.keywords.is_empty() {
            m.insert("keywords".into(), json!(self.keywords));
        }
        if !self.actions.is_empty() {
            m.insert("actions".into(), json!(self.actions));
        }
        Value::Object(m)
    }
}

/// Fluent builder for a List UI. `handlesSearch` defaults to true (the extension
/// then receives `search` events on query changes).
#[derive(Default)]
pub struct List {
    sections: Vec<Value>,
    is_loading: bool,
    handles_search: bool,
    search_placeholder: Option<String>,
    filter: Option<Value>,
    empty_state: Option<Value>,
}

impl List {
    pub fn new() -> Self {
        Self { handles_search: true, ..Default::default() }
    }
    pub fn section(mut self, s: Value) -> Self {
        self.sections.push(s);
        self
    }
    pub fn loading(mut self, b: bool) -> Self {
        self.is_loading = b;
        self
    }
    /// handlesSearch: false — no `search` events for query changes.
    pub fn no_search(mut self) -> Self {
        self.handles_search = false;
        self
    }
    pub fn placeholder(mut self, s: &str) -> Self {
        self.search_placeholder = Some(s.to_owned());
        self
    }
    pub fn filter(mut self, f: Value) -> Self {
        self.filter = Some(f);
        self
    }
    pub fn empty_state(mut self, e: Value) -> Self {
        self.empty_state = Some(e);
        self
    }
    pub fn build(self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("list"));
        m.insert("sections".into(), json!(self.sections));
        m.insert("isLoading".into(), json!(self.is_loading));
        m.insert("handlesSearch".into(), json!(self.handles_search));
        if let Some(p) = self.search_placeholder {
            m.insert("searchPlaceholder".into(), json!(p));
        }
        if let Some(f) = self.filter {
            m.insert("filter".into(), f);
        }
        if let Some(e) = self.empty_state {
            m.insert("emptyState".into(), e);
        }
        Value::Object(m)
    }
}

/// EmptyState: `kind` is no-data|no-matches|permission-denied|failure.
pub fn empty_state(kind: &str, title: &str, message: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("kind".into(), json!(kind));
    m.insert("title".into(), json!(title));
    if let Some(msg) = message {
        m.insert("message".into(), json!(msg));
    }
    Value::Object(m)
}

/// Filter dropdown: one group of options; option ids travel back on `search`
/// as `filterID`.
pub fn filter(title: &str, options: Vec<(String, String)>) -> Value {
    json!({"title": title, "groups": [{"options": options
        .iter()
        .map(|(id, t)| json!({"id": id, "title": t}))
        .collect::<Vec<_>>()}]})
}

// ── Detail ───────────────────────────────────────────────────────────────────

/// Fluent builder for a Detail UI (spec §8).
#[derive(Default)]
pub struct Detail {
    markdown: String,
    is_loading: bool,
    actions: Vec<Value>,
    metadata: Vec<Value>,
}

impl Detail {
    pub fn new(markdown: &str) -> Self {
        Self { markdown: markdown.to_owned(), ..Default::default() }
    }
    pub fn loading(mut self, b: bool) -> Self {
        self.is_loading = b;
        self
    }
    pub fn action(mut self, a: Action) -> Self {
        self.actions.push(a.build());
        self
    }
    pub fn metadata(mut self, m: Value) -> Self {
        self.metadata.push(m);
        self
    }
    pub fn build(self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("detail"));
        m.insert("markdown".into(), json!(self.markdown));
        m.insert("isLoading".into(), json!(self.is_loading));
        m.insert("actions".into(), json!(self.actions));
        if !self.metadata.is_empty() {
            m.insert("metadata".into(), json!(self.metadata));
        }
        Value::Object(m)
    }
}

/// Metadata row: {"type":"text","label","value"}.
pub fn meta_text(label: &str, value: &str) -> Value {
    json!({"type": "text", "label": label, "value": value})
}

/// Metadata row of tags; values are (title, color) pairs.
pub fn meta_tags(label: &str, values: Vec<(String, String)>) -> Value {
    json!({"type": "tags", "label": label, "values": values
        .iter()
        .map(|(t, c)| json!({"title": t, "color": c}))
        .collect::<Vec<_>>()})
}

// ── Menu-bar (spec §11) ──────────────────────────────────────────────────────

/// One menu-bar Section: {"title"?, "items":[…]}. Drawn with a separator.
pub fn menu_section(title: Option<&str>, items: Vec<Value>) -> Value {
    let mut m = Map::new();
    if let Some(t) = title {
        m.insert("title".into(), json!(t));
    }
    m.insert("items".into(), json!(items));
    Value::Object(m)
}

/// Action item: {"type":"action","id","title","shortcut"?,"checked"?}.
/// `shortcut` encodes {"key":…,"modifiers":[…]}; `checked` only when true.
pub fn menu_action(id: &str, title: &str, shortcut: Option<(&str, &[&str])>, checked: bool) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("action"));
    m.insert("id".into(), json!(id));
    m.insert("title".into(), json!(title));
    if let Some((key, mods)) = shortcut {
        m.insert("shortcut".into(), json!({"key": key, "modifiers": mods}));
    }
    if checked {
        m.insert("checked".into(), json!(true));
    }
    Value::Object(m)
}

/// Label item: {"type":"label","title"} — dimmed, does nothing.
pub fn menu_label(title: &str) -> Value {
    json!({"type": "label", "title": title})
}

/// Submenu item: {"type":"submenu","title","sections":[Section]}.
pub fn menu_submenu(title: &str, sections: Vec<Value>) -> Value {
    json!({"type": "submenu", "title": title, "sections": sections})
}

/// Fluent builder for the menu-bar UI. `isLoading`/`isHidden` are always
/// encoded; `title` and the sections are omitted-free per spec (sections
/// always present, possibly empty).
#[derive(Default)]
pub struct MenuBar {
    title: Option<String>,
    is_loading: bool,
    is_hidden: bool,
    sections: Vec<Value>,
}

impl MenuBar {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn title(mut self, t: &str) -> Self {
        self.title = Some(t.to_owned());
        self
    }
    pub fn loading(mut self, b: bool) -> Self {
        self.is_loading = b;
        self
    }
    pub fn hidden(mut self, b: bool) -> Self {
        self.is_hidden = b;
        self
    }
    pub fn section(mut self, s: Value) -> Self {
        self.sections.push(s);
        self
    }
    pub fn build(self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("menu-bar"));
        if let Some(t) = self.title {
            m.insert("title".into(), json!(t));
        }
        m.insert("isLoading".into(), json!(self.is_loading));
        m.insert("isHidden".into(), json!(self.is_hidden));
        m.insert("sections".into(), json!(self.sections));
        Value::Object(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_encodes_disabled_only_when_true() {
        assert_eq!(
            Action::new("a", "Do").build(),
            json!({"id": "a", "title": "Do"})
        );
        assert_eq!(
            Action::new("a", "Do").disabled().build(),
            json!({"id": "a", "title": "Do", "disabled": true})
        );
        assert_eq!(
            Action::new("e", "Eject").destructive().build(),
            json!({"id": "e", "title": "Eject", "role": "destructive"})
        );
    }

    #[test]
    fn action_submenu_nests_children() {
        let a = Action::new("ctx", "Preheat with Context")
            .submenu(vec![Action::new("8k", "8K"), Action::new("128k", "128K")])
            .build();
        assert_eq!(
            a,
            json!({"id": "ctx", "title": "Preheat with Context",
                "group": {"kind": "submenu",
                    "actions": [{"id": "8k", "title": "8K"}, {"id": "128k", "title": "128K"}]}})
        );
    }

    #[test]
    fn item_requires_title_and_omits_absent_fields() {
        let i = Item::new("m1", "Big").subtitle("org/Big").build();
        assert_eq!(i, json!({"id": "m1", "title": "Big", "subtitle": "org/Big"}));
        let i = Item::new("m1", "Big")
            .accessory(acc_tag("Loaded", "green"))
            .keywords(&["m1", "strata"])
            .action(Action::new("p", "Preheat"))
            .build();
        assert_eq!(
            i,
            json!({"id": "m1", "title": "Big",
                "accessories": [{"type": "tag", "text": "Loaded", "color": "green"}],
                "keywords": ["m1", "strata"],
                "actions": [{"id": "p", "title": "Preheat"}]})
        );
    }

    #[test]
    fn list_builds_the_wire_shape() {
        let l = List::new()
            .placeholder("Search models")
            .section(section(Some("Strata"), Some("3 models"), vec![Item::new("a", "A").build()]))
            .filter(filter("Backend", vec![("all".into(), "All Models".into())]))
            .empty_state(empty_state("no-data", "No models yet", None))
            .build();
        assert_eq!(
            l,
            json!({"type": "list", "isLoading": false, "handlesSearch": true,
                "searchPlaceholder": "Search models",
                "sections": [{"title": "Strata", "subtitle": "3 models",
                    "items": [{"id": "a", "title": "A"}]}],
                "filter": {"title": "Backend", "groups": [{"options": [{"id": "all", "title": "All Models"}]}]},
                "emptyState": {"kind": "no-data", "title": "No models yet"}})
        );
        // usesPagination is confirmed unset on the models list — never encoded.
        assert!(l.get("usesPagination").is_none());
    }

    #[test]
    fn detail_builds_the_wire_shape() {
        let d = Detail::new("# Hi")
            .action(Action::new("r", "Refresh"))
            .metadata(meta_text("Host", "Awake"))
            .metadata(meta_tags("Strata", vec![("Big".into(), "green".into())]))
            .build();
        assert_eq!(
            d,
            json!({"type": "detail", "markdown": "# Hi", "isLoading": false,
                "actions": [{"id": "r", "title": "Refresh"}],
                "metadata": [{"type": "text", "label": "Host", "value": "Awake"},
                    {"type": "tags", "label": "Strata", "values": [{"title": "Big", "color": "green"}]}]})
        );
        // No metadata → the key is omitted.
        let d = Detail::new("").build();
        assert!(d.get("metadata").is_none());
    }

    #[test]
    fn menu_bar_builds_the_wire_shape() {
        let mb = MenuBar::new()
            .title("Sync")
            .section(menu_section(None, vec![
                menu_action("refresh", "Refresh", None, false),
                menu_action("keep", "Keep awake", Some(("k", &["command"])), true),
                menu_label("Last: 2 min ago"),
                menu_submenu("More", vec![menu_section(None, vec![menu_action("x", "X", None, false)])]),
            ]))
            .build();
        assert_eq!(
            mb,
            json!({"type": "menu-bar", "title": "Sync", "isLoading": false, "isHidden": false,
                "sections": [{"items": [
                    {"type": "action", "id": "refresh", "title": "Refresh"},
                    {"type": "action", "id": "keep", "title": "Keep awake",
                     "shortcut": {"key": "k", "modifiers": ["command"]}, "checked": true},
                    {"type": "label", "title": "Last: 2 min ago"},
                    {"type": "submenu", "title": "More",
                     "sections": [{"items": [{"type": "action", "id": "x", "title": "X"}]}]}]}]})
        );
        // No title → key omitted; isLoading/isHidden/sections always present.
        let bare = MenuBar::new().build();
        assert_eq!(
            bare,
            json!({"type": "menu-bar", "isLoading": false, "isHidden": false, "sections": []})
        );
        assert!(bare.get("title").is_none());
    }
}
