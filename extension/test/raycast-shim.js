// A stand-in for the host's @raycast/api: components render as plain elements
// (so a test can find them and press their actions), APIs record what they did.
const React = require("react");

const log = { huds: [], toasts: [], opened: [], launched: [], alerts: [] };
let prefs = {};
let apps = [];

const SLOTS = ["actions", "metadata", "searchBarAccessory", "detail"];
function host(name) {
  // Raycast passes some elements as props (actions={<ActionPanel/>}): render those too.
  const C = (props) =>
    React.createElement(
      "x-" + name,
      props,
      props.children,
      ...SLOTS.filter((k) => React.isValidElement(props[k])).map((k) => React.cloneElement(props[k], { key: "slot-" + k })),
    );
  C.displayName = name;
  return C;
}
const named = (name, parts) => Object.assign(host(name), Object.fromEntries(parts.map((p) => [p, host(name + "." + p)])));

const List = named("List", ["Item", "Section", "EmptyView"]);
List.Dropdown = named("List.Dropdown", ["Item", "Section"]);
const Detail = host("Detail");
Detail.Metadata = named("Detail.Metadata", ["Label", "Separator", "Link"]);
Detail.Metadata.TagList = named("Detail.Metadata.TagList", ["Item"]);
const ActionPanel = named("ActionPanel", ["Section", "Submenu"]);
const Action = named("Action", ["Push", "CopyToClipboard", "OpenInBrowser"]);
Action.Style = { Regular: "regular", Destructive: "destructive" };
const MenuBarExtra = named("MenuBarExtra", ["Item", "Section", "Submenu", "Separator"]);

const anyName = new Proxy({}, { get: (_, k) => String(k) });

class FakeToast {
  constructor(o) {
    Object.assign(this, o);
    this.history = [];
  }
  set title(t) { this._title = t; this.history && this.history.push(`${this.style}: ${t}`); }
  get title() { return this._title; }
  hide() { this.hidden = true; }
}

const cacheStore = new Map();
class Cache {
  get(k) { return cacheStore.get(k); }
  set(k, v) { cacheStore.set(k, v); }
}

module.exports = {
  Cache,
  __log: log,
  __setPrefs: (p) => { prefs = p; },
  __setApps: (a) => { apps = a.map((bundleId) => ({ name: bundleId, bundleId, path: "/Applications/x.app" })); },
  getApplications: async () => apps,
  getPreferenceValues: () => prefs,
  List, Detail, ActionPanel, Action, MenuBarExtra,
  Icon: anyName,
  Color: anyName,
  Toast: { Style: { Animated: "animated", Success: "success", Failure: "failure" } },
  Alert: { ActionStyle: { Default: "default", Destructive: "destructive", Cancel: "cancel" } },
  LaunchType: { UserInitiated: "userInitiated", Background: "background" },
  showToast: async (o) => {
    const t = new FakeToast(o);
    t.history.push(`${o.style}: ${o.title}`);
    log.toasts.push(t);
    return t;
  },
  showHUD: async (t) => { log.huds.push(t); },
  confirmAlert: async (o) => { log.alerts.push(o.title); return true; },
  open: async (target, app) => { log.opened.push([target, app]); },
  launchCommand: async (o) => { log.launched.push(o.name); },
  openExtensionPreferences: async () => {},
};
