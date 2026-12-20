// Host Status: the proxy's status, live.
import {
  Action,
  ActionPanel,
  Alert,
  Color,
  confirmAlert,
  Detail,
  Icon,
  openExtensionPreferences,
} from "@raycast/api";
import { ejectAll, getStatus, hostName, humanSecs, purge, sleep, Status, wake } from "./lib/api";
import { usePolling } from "./lib/hooks";
import { phaseText, withToast } from "./lib/run";
import BasaltMonitor from "./basalt-monitor";
import Monitor from "./monitor";

export default function Command() {
  const { data: s, error, isLoading, refresh } = usePolling<Status>(getStatus, 3_000);

  // The last status stays on screen, marked as old, when the proxy stops answering.
  const stale = error && s ? `> ⚠️ **Can't read the proxy right now** (showing the last status): ${error}\n\n` : "";
  const markdown = s ? stale + statusMarkdown(s) : error ? `## Can't read the proxy\n\n${error}` : "";

  return (
    <Detail
      isLoading={isLoading}
      navigationTitle={`${hostName(s)} Status`}
      markdown={markdown}
      metadata={s && <StatusMetadata s={s} />}
      actions={<StatusActions s={s} refresh={refresh} />}
    />
  );
}

function StatusMetadata({ s }: { s: Status }) {
  const pc = s.host_up
    ? { value: "Awake", color: Color.Green }
    : s.phase === "waking"
      ? { value: "Waking…", color: Color.Orange }
      : { value: "Asleep", color: Color.SecondaryText };
  const strata = s.strata_loading_model
    ? `Loading ${s.strata_loading_model}`
    : s.strata_loaded
      ? `${s.strata_loaded} (loaded)`
      : s.strata_running
        ? `${s.strata_running} (running)`
        : s.strata_up
          ? "Running"
          : "Stopped";
  const ollama = s.ollama_loaded.length ? s.ollama_loaded.join(", ") : s.ollama_up ? "Running, nothing loaded" : "Stopped";
  const basalt = s.basalt_loading_model
    ? `Loading ${s.basalt_loading_model}`
    : s.basalt_loaded && s.basalt_loaded.length
      ? `${s.basalt_loaded.join(", ")} (loaded)`
      : s.basalt_up
        ? "Running, no model loaded"
        : "Stopped";
  const sleepIn = s.eject_suspend_in_secs ?? s.suspend_in_secs;
  return (
    <Detail.Metadata>
      <Detail.Metadata.TagList title={hostName(s)}>
        <Detail.Metadata.TagList.Item text={pc.value} color={pc.color} />
      </Detail.Metadata.TagList>
      {phaseText(s.phase) && <Detail.Metadata.Label title="Doing" text={phaseText(s.phase)} icon={Icon.CircleProgress} />}
      <Detail.Metadata.Separator />
      <Detail.Metadata.Label title="Strata" text={strata} icon={Icon.ComputerChip} />
      <Detail.Metadata.Label title="Basalt" text={basalt} icon={Icon.Mountain} />
      <Detail.Metadata.Label title="Ollama" text={ollama} icon={Icon.Box} />
      <Detail.Metadata.Label title="Ready to answer" text={s.ready_models.join(", ") || "—"} />
      <Detail.Metadata.Separator />
      <Detail.Metadata.Label title="Answers running" text={`${s.inflight}`} />
      <Detail.Metadata.Label
        title="Sleeps"
        text={
          s.keep_awake
            ? "Cancelled (keep-awake)"
            : sleepIn != null
              ? `in ${humanSecs(sleepIn)}`
              : s.host_up && !s.woken_by_proxy
                ? "Never on its own (woken manually)"
                : "—"
        }
        icon={Icon.Moon}
      />
      {s.strata_keep_alive && <Detail.Metadata.Label title="Strata keep-alive" text={s.strata_keep_alive} />}
    </Detail.Metadata>
  );
}

function StatusActions({ s, refresh }: { s?: Status; refresh: () => void }) {
  return (
    <ActionPanel>
      <ActionPanel.Section>
        <Action title="Refresh" icon={Icon.ArrowClockwise} shortcut={{ modifiers: ["cmd"], key: "r" }} onAction={refresh} />
        <Action.Push title="Strata Monitor" icon={Icon.Gauge} shortcut={{ modifiers: ["cmd"], key: "m" }} target={<Monitor />} />
      <Action.Push title="Basalt Monitor" icon={Icon.Gauge} shortcut={{ modifiers: ["cmd", "shift"], key: "m" }} target={<BasaltMonitor />} />
      </ActionPanel.Section>
      <ActionPanel.Section>
        <Action
          title="Preheat Strata"
          icon={Icon.Bolt}
          shortcut={{ modifiers: ["cmd"], key: "p" }}
          onAction={() => withToast("Preheating Strata…", () => wake({ backend: "strata" }), refresh)}
        />
        <Action
          title="Preheat Basalt"
          icon={Icon.Bolt}
          shortcut={{ modifiers: ["cmd", "shift"], key: "p" }}
          onAction={() => withToast("Preheating Basalt…", () => wake({ backend: "basalt" }), refresh)}
        />
        {!s?.host_up && (
          <Action
            title={`Wake ${hostName(s)}`}
            icon={Icon.Sun}
            shortcut={{ modifiers: ["cmd"], key: "w" }}
            onAction={() => withToast("Waking…", () => wake({ backend: "none" }), refresh)}
          />
        )}
        {(s?.strata_loaded || (s?.basalt_loaded?.length ?? 0) > 0 || (s?.ollama_loaded.length ?? 0) > 0) && (
          <Action
            title="Eject All Models"
            icon={Icon.Eject}
            shortcut={{ modifiers: ["cmd"], key: "e" }}
            onAction={() => withToast("Ejecting…", () => ejectAll(), refresh)}
          />
        )}
        {s?.host_up && (
          <Action
            title={`Sleep ${hostName(s)}`}
            icon={Icon.Moon}
            style={Action.Style.Destructive}
            shortcut={{ modifiers: ["cmd", "shift"], key: "s" }}
            onAction={async () => {
              const busy = s.inflight > 0 ? ` ${s.inflight} answer(s) are still running and will be cut off.` : "";
              if (
                await confirmAlert({
                  title: `Put ${hostName(s)} to sleep?`,
                  message: `This stops Strata and Ollama.${busy}`,
                  primaryAction: { title: "Sleep", style: Alert.ActionStyle.Destructive },
                })
              ) {
                await withToast("Going to sleep…", sleep, refresh);
              }
            }}
          />
        )}
      </ActionPanel.Section>
      <ActionPanel.Section>
        <Action
          title="Refresh Model Lists"
          icon={Icon.Repeat}
          shortcut={{ modifiers: ["cmd", "shift"], key: "r" }}
          onAction={() => withToast("Refreshing model lists…", purge, refresh)}
        />
        <Action title="Open Extension Settings" icon={Icon.Gear} onAction={openExtensionPreferences} />
      </ActionPanel.Section>
    </ActionPanel>
  );
}

/** The status message as a page; its error part (from "⚠️ Last error") as a code block. */
function statusMarkdown(s: Status): string {
  const lines = s.message.split("\n");
  const err = lines.findIndex((l) => l.startsWith("⚠️"));
  const head = err < 0 ? lines : lines.slice(0, err);
  let md = `## ${head[0]}\n\n${head.slice(1).join("  \n")}`;
  if (s.last_error) md += `\n\n---\n**⚠️ Last error**\n\n\`\`\`\n${s.last_error}\n\`\`\``;
  return md;
}
