/* Which orb the voice island shows. The orbs are the thinking-orbs set that Aloe's chat uses
   (aloe-ui: components/chat/AgentOrb.tsx), so a status reads the same in both places. This is a
   plain module, with no React, because the island is plain DOM (voice-overlay.ts).

   The phase picks the orb; while Aloe is thinking, the status line it is reporting ("Searching
   Gmail...", "Clicking...") picks which one, and whether it is driving the computer decides between
   the pointer orbs and the rest. */

export type OrbSpec = { state: string; variant?: string };

type Phase = "idle" | "listening" | "transcribing" | "thinking" | "speaking" | "asking" | "done" | "error";

const spec = (state: string, variant?: string): OrbSpec => ({ state, variant });

/* What a computer-use step is doing, from its status ("Clicking...", "Typing...", "Zooming in...");
   the default pointer covers opening apps, key presses and everything else. */
function usingVariant(status: string): string | undefined {
  if (/\b(click|tap|double-click)/.test(status)) return "tap";
  if (/\btyp(e|ed|ing)\b/.test(status)) return "type";
  if (/\bscroll/.test(status)) return "scroll";
  if (/\bzoom/.test(status)) return "zoom";
  if (/\b(screenshot|captur|looking at the screen|snapshot)/.test(status)) return "snap";
  return undefined;
}

function activity(status: string | null, control: boolean): OrbSpec {
  const text = (status ?? "").toLowerCase().trim();
  if (control) return spec("using", usingVariant(text));
  if (!text) return spec("reasoning");
  if (/^aloe's model is busy/.test(text)) return spec("retrying", /backup/.test(text) ? "surge" : undefined);
  if (/^summarizing earlier context/.test(text)) return spec("compacting", /in the background/.test(text) ? "fuse" : "squeeze");
  if (/\b(monitor|schedul|watch)/.test(text)) return spec("background", "spiral");
  if (/\b(gmail|email|inbox|outlook|drive|calendar|memory|github|board)/.test(text)) return spec("searching", "lighthouse");
  if (/\b(search|look(ing)? up|browsing|reading the web|weather)/.test(text)) return spec("searching");
  if (/\b(run(ning)?|build|test|command|terminal|install)/.test(text)) return spec("working", "gyro");
  if (/^(thinking|working)\b/.test(text)) return spec("reasoning");
  return spec("working");
}

export function voiceOrb(phase: Phase, status: string | null, control: boolean): OrbSpec {
  switch (phase) {
    case "listening":
      return spec("using", "record"); // the recording light
    case "transcribing":
      return control ? spec("using") : spec("working");
    case "thinking":
      return activity(status, control);
    case "speaking":
      return spec("idle", "blink"); // present, and talking
    case "asking":
      return spec("waiting"); // waiting for your answer
    default:
      return spec("idle"); // done, error: held still (see voice-overlay.ts)
  }
}
