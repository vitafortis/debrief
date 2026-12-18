import { eq } from "drizzle-orm";
import { aiConfigured, devices, listReady, ownerNow, settingBool, settingNumber, waiting, waitingLine } from "@debrief/core";
import { deviceSlug } from "@debrief/core/uploads";
import { db } from "@/lib/db";
import { apiKey, json } from "@/lib/api-key";

export const dynamic = "force-dynamic";

/**
 * What the recorder reminds you of: recordings from this computer ready since
 * `since` (a nudge after each call), and what's waiting overall (the morning
 * reminder, from this device's context when it has one), with when the
 * working day starts here.
 */
export async function GET(req: Request) {
  const key = await apiKey(req);
  if (key instanceof Response) return key;
  const params = new URL(req.url).searchParams;
  const device = deviceSlug(params.get("device") || "");
  const since = new Date(params.get("since") || Date.now() - 6 * 3600_000);
  if (Number.isNaN(since.getTime())) return json({ error: "since: not a date" }, 400);
  const [rule] = device ? await db().select().from(devices).where(eq(devices.name, device)) : [];
  const [ready, w] = await Promise.all([
    device ? listReady(db(), device, since, aiConfigured() && settingBool("AUTO_EXTRACT")) : [],
    waiting(db(), rule?.context ?? null),
  ]);
  const now = ownerNow();
  return json({
    ready: ready.map((m) => ({ id: m.id, title: m.displayTitle, pendingTasks: m.pendingTasks, summary: !!m.summary })),
    waiting: { ...w, line: waitingLine(w) },
    // The morning reminder is due from the start of working hours on a weekday, in the owner's time zone.
    today: now.day,
    digestDue: now.weekday && now.hour >= settingNumber("WORK_DAY_START"),
  });
}
