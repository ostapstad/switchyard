// Basalt Monitor: Basalt's own /metrics through the proxy, refreshed every few seconds.
import { Action, ActionPanel, Detail, Icon, openExtensionPreferences } from "@raycast/api";
import { getBasaltMetrics, getStatus, hostName, Status, wake } from "./lib/api";
import { usePolling } from "./lib/hooks";
import { withToast } from "./lib/run";

interface View {
  status: Status;
  /** Basalt's /metrics object; undefined while the PC sleeps or Basalt isn't running. */
  metrics?: Record<string, unknown>;
  /** Why there's no metrics. */
  note?: string;
}

function num(v: unknown): string | undefined {
  return typeof v === "number" && Number.isFinite(v) ? String(Math.round(v * 10) / 10) : undefined;
}

function obj(v: unknown): Record<string, unknown> | undefined {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : undefined;
}

function summary(m: Record<string, unknown>, s: Status): string {
  const lines: string[] = [];
  const loaded = s.basalt_loaded ?? [];
  lines.push(`**Loaded:** ${loaded.length ? loaded.join(", ") : "—"}`);
  const live = obj(m.live);
  const tok = num(live?.tok_s) ?? num(m.tok_s);
  if (tok) lines.push(`**Decode:** ${tok} tok/s`);
  const gen = num(live?.generated);
  if (gen) lines.push(`**Generated:** ${gen}`);
  const swap = obj(m.swap);
  if (swap) lines.push(`**Swap:** ${JSON.stringify(swap)}`);
  const queue = obj(m.queue_limits);
  if (queue) lines.push(`**Queue limits:** ${JSON.stringify(queue)}`);
  return lines.join("\n\n");
}

async function load(): Promise<View> {
  const status = await getStatus();
  if (!status.host_up) return { status, note: status.phase === "waking" ? `⏰ ${hostName(status)} is waking up…` : `💤 ${hostName(status)} is asleep.` };
  if (!status.basalt_up) return { status, note: "Basalt isn't running.\nPreheat it (⌘⇧P) to start it." };
  try {
    return { status, metrics: await getBasaltMetrics() };
  } catch (e) {
    const why = e instanceof Error ? e.message : String(e);
    return { status, note: `Couldn't read Basalt's metrics through the proxy:\n\n\`\`\`\n${why}\n\`\`\`` };
  }
}

export default function Command() {
  const { data, error, isLoading, refresh } = usePolling<View>(load, 3_000);
  const s = data?.status;

  const markdown = error
    ? `## Can't read the proxy\n\n${error}`
    : data?.metrics !== undefined
      ? `# Basalt\n\n${summary(data.metrics, data.status)}\n\n\`\`\`json\n${JSON.stringify(data.metrics).slice(0, 4000)}\n\`\`\``
      : data?.note
        ? `## ${data.note.split("\n")[0]}\n\n${data.note.split("\n").slice(1).join("\n")}`
        : "";

  return (
    <Detail
      isLoading={isLoading}
      navigationTitle={s ? `Basalt Monitor · ${s.message.split("\n")[0]}` : "Basalt Monitor"}
      markdown={markdown}
      actions={
        <ActionPanel>
          <Action title="Refresh" icon={Icon.ArrowClockwise} shortcut={{ modifiers: ["cmd"], key: "r" }} onAction={refresh} />
          {(!s?.basalt_up || !(s?.basalt_loaded && s.basalt_loaded.length)) && (
            <Action
              title="Preheat Basalt"
              icon={Icon.Bolt}
              shortcut={{ modifiers: ["cmd", "shift"], key: "p" }}
              onAction={() => withToast("Preheating Basalt…", () => wake({ backend: "basalt" }), refresh)}
            />
          )}
          {s && !s.host_up && (
            <Action
              title={`Wake ${hostName(s)}`}
              icon={Icon.Sun}
              shortcut={{ modifiers: ["cmd"], key: "w" }}
              onAction={() => withToast("Waking…", () => wake({ backend: "none" }), refresh)}
            />
          )}
          <Action title="Open Extension Settings" icon={Icon.Gear} onAction={openExtensionPreferences} />
        </ActionPanel>
      }
    />
  );
}
