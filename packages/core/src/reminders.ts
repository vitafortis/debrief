/**
 * What's waiting for you: recordings not opened yet and action items not dealt
 * with. The recorder shows it as a reminder on your desktop, and calendar-sync
 * posts it to Slack each working morning.
 */
import { eq, isNull, or, sql } from "drizzle-orm";
import type { Db } from "./db";
import { listUnviewed } from "./meetings";
import { slackWebhookFor } from "./notes";
import { tasks } from "./schema";
import { publicUrl, saveSettings, setting, settingBool, settingNumber, timeZone } from "./settings";

/** Today, and the hour and weekday now, in the owner's time zone. */
export function ownerNow(now = new Date()) {
  const parts = Object.fromEntries(
    new Intl.DateTimeFormat("en-US", { timeZone: timeZone(), year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", hourCycle: "h23", weekday: "short" })
      .formatToParts(now)
      .map((p) => [p.type, p.value])
  );
  return { day: `${parts.year}-${parts.month}-${parts.day}`, hour: Number(parts.hour), weekday: !["Sat", "Sun"].includes(parts.weekday) };
}

export type Waiting = {
  toReview: number;
  recordings: { id: string; title: string; pendingTasks: number }[];
  toApprove: number;
  toSend: number;
  overdue: number;
};

export async function waiting(db: Db, context?: string | null): Promise<Waiting> {
  const unviewed = await listUnviewed(db, context, 5);
  const [c] = await db
    .select({
      toApprove: sql<number>`count(*) filter (where ${tasks.status} = 'pending')::int`,
      toSend: sql<number>`count(*) filter (where ${tasks.status} = 'approved')::int`,
      overdue: sql<number>`count(*) filter (where ${tasks.status} in ('pending', 'approved') and ${tasks.dueDate} < ${ownerNow().day})::int`,
    })
    .from(tasks)
    .where(context ? or(eq(tasks.context, context), isNull(tasks.context)) : undefined);
  return {
    toReview: unviewed.count,
    recordings: unviewed.items.map((m) => ({ id: m.id, title: m.displayTitle, pendingTasks: m.pendingTasks })),
    toApprove: c?.toApprove ?? 0,
    toSend: c?.toSend ?? 0,
    overdue: c?.overdue ?? 0,
  };
}

export const anythingWaiting = (w: Waiting) => w.toReview + w.toApprove + w.toSend + w.overdue > 0;

const n = (count: number, one: string, many = `${one}s`) => `${count} ${count === 1 ? one : many}`;

/** "2 recordings to review · 5 action items to approve · 1 overdue" */
export function waitingLine(w: Waiting) {
  return [
    w.toReview && `${n(w.toReview, "recording")} to review`,
    w.toApprove && `${n(w.toApprove, "action item")} to approve`,
    w.toSend && `${w.toSend} approved, not sent`,
    w.overdue && `${w.overdue} overdue`,
  ]
    .filter(Boolean)
    .join(" · ");
}

/** The Slack digest: the line, then the recordings to review with links. */
export function digestMessage(w: Waiting) {
  const base = publicUrl();
  const link = (path: string, text: string) => (base ? `<${base}${path}|${text}>` : text);
  const lines = w.recordings.map((r) => `• ${link(`/recordings/${r.id}`, r.title)}${r.pendingTasks ? ` (${n(r.pendingTasks, "action item")})` : ""}`);
  if (w.toReview > w.recordings.length) lines.push(`• and ${w.toReview - w.recordings.length} more`);
  const actions = [w.toReview && link("/recordings?show=new", "Review recordings"), (w.toApprove || w.toSend || w.overdue) && link("/tasks?status=pending", "Review action items")].filter(Boolean);
  const text = `Waiting in Debrief: ${waitingLine(w)}`;
  return {
    text,
    blocks: [
      { type: "section", text: { type: "mrkdwn", text: `*Waiting in Debrief:* ${waitingLine(w)}${lines.length ? `\n${lines.join("\n")}` : ""}` } },
      ...(actions.length ? [{ type: "context", elements: [{ type: "mrkdwn", text: actions.join("  ·  ") }] }] : []),
    ],
  };
}

/**
 * Posts the morning digest once each working day, at the start of your
 * working hours, when Slack is set up and something is waiting: to the main
 * webhook for everything, or with only per-context webhooks, to each its own.
 */
export async function sendSlackDigest(db: Db, now = new Date()) {
  if (!settingBool("SLACK_DIGEST")) return null;
  const t = ownerNow(now);
  if (!t.weekday || t.hour < settingNumber("WORK_DAY_START") || setting("SLACK_DIGEST_SENT") === t.day) return null;
  const targets: [string | null, string][] = [];
  const main = setting("SLACK_WEBHOOK_URL");
  if (main) targets.push([null, main]);
  else
    for (const pair of setting("SLACK_WEBHOOKS").split(",")) {
      const ctx = pair.slice(0, pair.indexOf(":")).trim();
      const hook = ctx && slackWebhookFor(ctx);
      if (hook) targets.push([ctx, hook]);
    }
  if (!targets.length) return null;
  const sent: string[] = [];
  for (const [ctx, hook] of targets) {
    const w = await waiting(db, ctx);
    if (!anythingWaiting(w)) continue;
    const res = await fetch(hook, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(digestMessage(w)), signal: AbortSignal.timeout(15_000) });
    if (!res.ok) throw new Error(`Slack: ${res.status} ${(await res.text().catch(() => "")).slice(0, 200)}`);
    sent.push(ctx ?? "everything");
  }
  // Marked even when nothing was waiting, so it isn't checked again until tomorrow.
  await saveSettings(db, { SLACK_DIGEST_SENT: t.day });
  return sent;
}
