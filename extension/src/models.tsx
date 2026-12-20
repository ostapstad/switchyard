// Preheat Model: every Strata preset and Ollama model, with what's loaded.
import { Action, ActionPanel, Color, Icon, List, openExtensionPreferences } from "@raycast/api";
import { useState } from "react";
import { eject, getModels, getStatus, modelState, ModelState, Models, purge, Status, title, wake } from "./lib/api";
import { refreshSoon, usePolling } from "./lib/hooks";
import { preheatAndWait, withToast } from "./lib/run";

type Backend = "strata" | "basalt" | "ollama";

const CONTEXTS: [string, string][] = [
  ["8K", "8192"],
  ["16K", "16384"],
  ["32K", "32768"],
  ["64K", "65536"],
  ["128K", "131072"],
];

const STATE_TAG: Record<ModelState, List.Item.Accessory | null> = {
  ready: { tag: { value: "Loaded", color: Color.Green }, tooltip: "Answers right away" },
  loading: { tag: { value: "Loading…", color: Color.Orange }, tooltip: "Being loaded" },
  running: { tag: { value: "Running", color: Color.Blue }, tooltip: "Its server runs; the model isn't in memory" },
  idle: null,
};

export default function Command() {
  const [filter, setFilter] = useState<"all" | Backend>("all");
  const models = usePolling<Models>(getModels, 10_000);
  const status = usePolling<Status>(getStatus, 3_000);
  const refresh = () => {
    models.refresh();
    status.refresh();
  };
  // The proxy re-reads the lists in the background: look again shortly after.
  const purgeLists = () => withToast("Refreshing model lists…", purge, () => refreshSoon(refresh));
  const isLoading = models.isLoading || status.isLoading;
  const error = models.error ?? status.error;
  const m = models.data;
  const s = status.data;

  const sections: [Backend, string, string[]][] = [
    ["strata", "Strata", m?.strata ?? []],
    ["basalt", "Basalt", m?.basalt ?? []],
    ["ollama", "Ollama", m?.ollama ?? []],
  ];

  return (
    <List
      isLoading={isLoading}
      searchBarPlaceholder="Search models"
      navigationTitle={s ? statusLine(s) : "Preheat Model"}
      searchBarAccessory={
        <List.Dropdown tooltip="Backend" value={filter} onChange={(v) => setFilter(v as "all" | Backend)}>
          <List.Dropdown.Item title="All Models" value="all" />
          <List.Dropdown.Item title="Strata" value="strata" />
          <List.Dropdown.Item title="Basalt" value="basalt" />
          <List.Dropdown.Item title="Ollama" value="ollama" />
        </List.Dropdown>
      }
    >
      {error && !m ? (
        <List.EmptyView
          icon={Icon.Warning}
          title="Can't read the proxy"
          description={error}
          actions={
            <ActionPanel>
              <Action title="Try Again" icon={Icon.ArrowClockwise} onAction={refresh} />
              <Action title="Open Extension Settings" icon={Icon.Gear} onAction={openExtensionPreferences} />
            </ActionPanel>
          }
        />
      ) : isLoading ? null : (
        <List.EmptyView
          icon={Icon.Box}
          title={filter === "all" ? "No models yet" : `No ${filter === "strata" ? "Strata" : filter === "basalt" ? "Basalt" : "Ollama"} models yet`}
          description="The proxy lists Strata presets and Basalt models after the PC's first wake, and Ollama models after Ollama first runs."
          actions={
            <ActionPanel>
              <Action title="Refresh Model Lists" icon={Icon.ArrowClockwise} onAction={purgeLists} />
            </ActionPanel>
          }
        />
      )}
      {error && m && (
        <List.Section title="Can't read the proxy right now">
          <List.Item
            title="Showing the last list"
            subtitle={error}
            icon={Icon.Warning}
            actions={
              <ActionPanel>
                <Action title="Try Again" icon={Icon.ArrowClockwise} onAction={refresh} />
                <Action title="Open Extension Settings" icon={Icon.Gear} onAction={openExtensionPreferences} />
              </ActionPanel>
            }
          />
        </List.Section>
      )}
      {sections
        .filter(([b, , ids]) => (filter === "all" || filter === b) && ids.length > 0)
        .map(([backend, name, ids]) => (
          <List.Section key={backend} title={name} subtitle={`${ids.length}`}>
            {ids.map((id) => (
              <ModelItem
                key={`${backend}:${id}`}
                id={id}
                backend={backend}
                models={m}
                status={s}
                refresh={refresh}
                purgeLists={purgeLists}
              />
            ))}
          </List.Section>
        ))}
    </List>
  );
}

function ModelItem(props: {
  id: string;
  backend: Backend;
  models?: Models;
  status?: Status;
  refresh: () => void;
  purgeLists: () => void;
}) {
  const { id, backend, models, status, refresh, purgeLists } = props;
  const label = title(models, id);
  const state = modelState(status, id, backend);
  const tag = STATE_TAG[state];
  // A name more than one backend has needs the backend said, or the proxy picks one.
  const both =
    !!models &&
    [models.strata, models.basalt, models.ollama].filter((l) => l.includes(id)).length > 1;
  const preheat = (numCtx?: string) =>
    withToast(`Preheating ${label}…`, () => wake({ model: id, numCtx, backend: both ? backend : undefined }), refresh);

  return (
    <List.Item
      title={label}
      subtitle={label !== id ? id : undefined}
      icon={backend === "strata" ? Icon.ComputerChip : backend === "basalt" ? Icon.Mountain : Icon.Box}
      keywords={[id, backend]}
      accessories={tag ? [tag] : []}
      actions={
        <ActionPanel>
          <ActionPanel.Section title={label}>
            <Action title="Preheat" icon={Icon.Bolt} onAction={() => preheat()} />
            <Action
              title="Preheat and Wait Until Ready"
              icon={Icon.Hourglass}
              shortcut={{ modifiers: ["cmd"], key: "return" }}
              onAction={() => preheatAndWait(id, label, { backend: both ? backend : undefined }, refresh)}
            />
            {backend === "ollama" && (
              <ActionPanel.Submenu title="Preheat with Context" icon={Icon.Gauge} shortcut={{ modifiers: ["cmd"], key: "k" }}>
                {CONTEXTS.map(([t, n]) => (
                  <Action key={n} title={t} onAction={() => preheat(n)} />
                ))}
              </ActionPanel.Submenu>
            )}
            {state !== "idle" && (
              <Action
                title="Eject"
                icon={Icon.Eject}
                shortcut={{ modifiers: ["cmd"], key: "e" }}
                onAction={() => withToast(`Ejecting ${label}…`, () => eject(backend, id), refresh)}
              />
            )}
            <Action.CopyToClipboard title="Copy Model ID" content={id} shortcut={{ modifiers: ["cmd", "shift"], key: "c" }} />
          </ActionPanel.Section>
          <ActionPanel.Section>
            <Action title="Refresh" icon={Icon.ArrowClockwise} shortcut={{ modifiers: ["cmd"], key: "r" }} onAction={refresh} />
            <Action
              title="Refresh Model Lists"
              icon={Icon.Repeat}
              shortcut={{ modifiers: ["cmd", "shift"], key: "r" }}
              onAction={purgeLists}
            />
          </ActionPanel.Section>
        </ActionPanel>
      }
    />
  );
}

function statusLine(s: Status): string {
  return s.message.split("\n")[0];
}
