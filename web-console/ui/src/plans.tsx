import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { ArrowLeft, CircleAlert, CircleCheck } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Text } from "./work";

/// An epic plan waiting for the team (cb-zeih.8), as `plan-review epics` lists it.
export type PlanSummary = { id: string; title: string; children: number; since?: string | null };
export type PlanChild = { id: string; title: string; note: string; critical: boolean };
/// One epic's plan, as `plan-review epic` reads it. `hash` is the wording every decision names.
export type Plan = { id: string; title: string; hash: string; waiting: boolean; children: PlanChild[]; approach: string; risks: string; guides: string };
type Reply = { done: boolean; text: string };

/// Where the plans live in the page's address: `#plans`, and `#plans/<id>` for one plan.
export type PlanRoute = { view: "list" } | { view: "plan"; id: string };
export function routeOf(hash: string): PlanRoute | undefined {
  if (hash === "#plans") return { view: "list" };
  const plan = /^#plans\/([A-Za-z0-9._-]+)$/.exec(hash);
  return plan ? { view: "plan", id: plan[1] } : undefined;
}

/// What leaving the open plan asks first, while it holds unsaved critical choices. Set by the plan
/// page alone; every way out of it - a button, a tab, browser back - goes through `requestLeave`.
type Guard = { dirty: () => boolean; ask: (go: () => void) => void };
let guard: Guard | undefined;
export function requestLeave(go: () => void) {
  if (guard?.dirty()) guard.ask(go); else go();
}

/// Moves the page to HASH (the board when empty) without asking anything: callers ask first.
export function navigate(hash: string, replace = false) {
  const url = hash || location.pathname + location.search;
  if (replace) history.replaceState(null, "", url); else history.pushState(null, "", url);
  window.dispatchEvent(new Event("cerebro-route"));
}

/// The address's hash, followed. Browser back or forward away from a plan with unsaved choices is
/// put back and asked about; the move happens only if the team discards them.
export function useHash() {
  const [hash, setHash] = useState(location.hash);
  const shown = useRef(location.hash);
  useEffect(() => {
    const follow = () => { shown.current = location.hash; setHash(location.hash); };
    const changed = () => {
      const next = location.hash;
      if (next === shown.current) return;
      if (guard?.dirty()) {
        history.pushState(null, "", shown.current || location.pathname + location.search);
        guard.ask(() => navigate(next, true));
        return;
      }
      follow();
    };
    window.addEventListener("hashchange", changed);
    window.addEventListener("popstate", changed);
    window.addEventListener("cerebro-route", follow);
    return () => {
      window.removeEventListener("hashchange", changed);
      window.removeEventListener("popstate", changed);
      window.removeEventListener("cerebro-route", follow);
    };
  }, []);
  return hash;
}

const headers = { "content-type": "application/json", "x-cerebro-input": "1" };
const post = (path: string, body: unknown) => fetch(path, { method: "POST", headers, body: JSON.stringify(body) });

export type PlansRead = { state: "loading" } | { state: "read"; plans: PlanSummary[] } | { state: "failed" };

/// The plans waiting. A list that cannot be read is a failure, never an empty list.
export function usePlans() {
  const [read, setRead] = useState<PlansRead>({ state: "loading" });
  const refresh = useCallback(async () => {
    try {
      const response = await fetch("/api/plans");
      if (!response.ok) throw new Error(response.statusText);
      const plans = await response.json() as unknown;
      if (!Array.isArray(plans)) throw new Error("not a list");
      setRead({ state: "read", plans: plans as PlanSummary[] });
    } catch {
      setRead({ state: "failed" });
    }
  }, []);
  return { read, refresh };
}

const childCount = (count: number) => count === 1 ? "1 child" : `${count} children`;
function sent(since?: string | null) {
  if (!since) return undefined;
  const time = Date.parse(since);
  if (Number.isNaN(time)) return undefined;
  const day = (at: number) => { const date = new Date(at); return Date.UTC(date.getFullYear(), date.getMonth(), date.getDate()); };
  const days = Math.round((day(Date.now()) - day(time)) / 86_400_000);
  return days <= 0 ? "sent today" : days === 1 ? "sent yesterday" : `sent ${days} days ago`;
}

/// Where focus goes when the list comes back: the row that opened the plan, or, after an approval,
/// the list's heading.
let returning: { row?: string; heading?: boolean } = {};
let openedFromList = false;

function Failure({ children, onRetry }: { children: ReactNode; onRetry: () => void }) {
  return <div role="alert" className="flex flex-wrap items-center gap-3 rounded-lg border border-destructive/30 bg-destructive/10 px-4 py-2 text-sm">
    <CircleAlert className="size-4 text-destructive" />{children}
    <Button variant="outline" size="sm" className="ml-auto" onClick={onRetry}>Try again</Button>
  </div>;
}

export function PlansList({ plans, refresh, flash }: { plans: PlansRead; refresh: () => Promise<void>; flash?: string }) {
  const heading = useRef<HTMLHeadingElement>(null);
  const rows = useRef(new Map<string, HTMLButtonElement>());
  useEffect(() => { void refresh(); }, []);
  useEffect(() => {
    if (returning.heading) { heading.current?.focus(); returning = {}; return; }
    if (returning.row && plans.state === "read") {
      (rows.current.get(returning.row) ?? heading.current)?.focus();
      returning = {};
    }
  }, [plans]);
  return <section aria-labelledby="plans-heading" className="flex flex-col gap-4">
    <div>
      <h2 id="plans-heading" ref={heading} tabIndex={-1} className="text-lg font-semibold outline-none">Plans to review</h2>
      <p className="text-sm text-muted-foreground">Epic plans waiting for the team's decision</p>
    </div>
    {flash && <p role="status" className="flex items-center gap-2 rounded-lg border border-emerald-500/30 bg-emerald-500/10 px-4 py-2 text-sm">
      <CircleCheck className="size-4 text-emerald-500" />{flash}
    </p>}
    {plans.state === "loading" ? <div aria-busy="true" className="h-16 animate-pulse rounded-lg bg-muted" />
      : plans.state === "failed" ? <Failure onRetry={() => void refresh()}>We couldn't load plans to review.</Failure>
      : plans.plans.length === 0 ? <div className="rounded-lg border border-dashed p-6 text-center">
        <p className="font-medium">No plans to review</p>
        <p className="text-sm text-muted-foreground">Epic plans waiting for the team's decision will appear here.</p>
      </div>
      : <ul className="flex flex-col gap-2">
        {plans.plans.map(plan => <li key={plan.id} className="flex flex-wrap items-center gap-3 rounded-lg border bg-card p-3">
          <div className="min-w-0 flex-1">
            <p className="font-medium break-words">{plan.title}</p>
            <p className="text-xs text-muted-foreground">{[childCount(plan.children), sent(plan.since)].filter(Boolean).join(" · ")}</p>
          </div>
          <Badge variant="outline" className="border-amber-500/40 text-amber-700 dark:text-amber-300">Needs review</Badge>
          <Button size="sm" data-plan={plan.id} aria-label={`Review plan: ${plan.title}`}
            ref={element => { if (element) rows.current.set(plan.id, element); else rows.current.delete(plan.id); }}
            onClick={() => { openedFromList = true; navigate(`#plans/${plan.id}`); }}>Review plan</Button>
        </li>)}
      </ul>}
  </section>;
}

type PlanRead = { state: "loading" } | { state: "read"; plan: Plan } | { state: "failed" };
const POLL_MS = 15_000;

/// A confirmation that keeps focus inside, starts on "Keep reviewing", closes on Escape and gives
/// focus back to whatever opened it.
function Confirm({ open, title, description, confirm, onKeep, onConfirm }: { open: boolean; title: string; description: string; confirm: string; onKeep: () => void; onConfirm: () => void }) {
  const keep = useRef<HTMLButtonElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  const confirmed = useRef(false);
  if (open && !opener.current) { opener.current = document.activeElement as HTMLElement | null; confirmed.current = false; }
  return <Dialog open={open} onOpenChange={next => { if (!next) onKeep(); }}
    onOpenChangeComplete={next => { if (!next) opener.current = null; }}>
    <DialogContent showCloseButton={false} initialFocus={keep} finalFocus={() => confirmed.current ? false : opener.current ?? true}>
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
        <DialogDescription>{description}</DialogDescription>
      </DialogHeader>
      <DialogFooter>
        <Button ref={keep} variant="outline" onClick={onKeep}>Keep reviewing</Button>
        <Button onClick={() => { confirmed.current = true; onConfirm(); }}>{confirm}</Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>;
}

function Section({ id, title, children }: { id: string; title: string; children: ReactNode }) {
  return <section aria-labelledby={id} className="flex flex-col gap-2">
    <h3 id={id} className="text-base font-semibold">{title}</h3>
    {children}
  </section>;
}

function Prose({ source, empty }: { source: string; empty: string }) {
  return source.trim() ? <Text source={source} /> : <p className="text-sm text-muted-foreground">{empty}</p>;
}

export function PlanPage({ id, onDecided }: { id: string; onDecided: (flash?: string) => void }) {
  const [read, setRead] = useState<PlanRead>({ state: "loading" });
  const [changed, setChanged] = useState(false);
  const [saved, setSaved] = useState<Set<string>>(new Set());
  const [chosen, setChosen] = useState<Set<string>>(new Set());
  const [save, setSave] = useState<"idle" | "saving" | "saved" | "failed">("idle");
  const [confirming, setConfirming] = useState(false);
  const [approval, setApproval] = useState<"idle" | "approving" | "failed">("idle");
  const [requesting, setRequesting] = useState(false);
  const [note, setNote] = useState("");
  const [blank, setBlank] = useState(false);
  const [sending, setSending] = useState<"idle" | "sending" | "failed">("idle");
  const [leaving, setLeaving] = useState<() => void>();
  const noteBox = useRef<HTMLTextAreaElement>(null);
  const requestButton = useRef<HTMLButtonElement>(null);
  const discarded = useRef(false);

  const plan = read.state === "read" ? read.plan : undefined;
  const children = plan?.children ?? [];
  const dirty = children.some(child => chosen.has(child.id) !== saved.has(child.id));
  const state = useRef({ dirty, plan });
  state.current = { dirty, plan };

  /// Reads the plan. A reload keeps the team's unsaved choices for every child still in it.
  const load = useCallback(async (reload: boolean) => {
    try {
      const response = await fetch(`/api/plans/${encodeURIComponent(id)}`);
      if (!response.ok) throw new Error(response.statusText);
      const next = await response.json() as Plan;
      if (!next || !Array.isArray(next.children)) throw new Error("not a plan");
      if (!reload && !next.waiting) { navigate("#plans", true); return; }
      const before = state.current.plan;
      const nextSaved = new Set(next.children.filter(child => child.critical).map(child => child.id));
      setChosen(current => {
        if (!before) return new Set(nextSaved);
        const was = new Set(before.children.filter(child => child.critical).map(child => child.id));
        return new Set(next.children.filter(child => current.has(child.id) !== was.has(child.id) ? current.has(child.id) : nextSaved.has(child.id)).map(child => child.id));
      });
      setSaved(nextSaved);
      setRead({ state: "read", plan: next });
      setChanged(!next.waiting);
    } catch {
      if (!reload) setRead({ state: "failed" });
    }
  }, [id]);

  useEffect(() => { void load(false); }, [load]);
  // The open plan is read again every so often; a different wording, or a plan decided elsewhere,
  // pauses the review rather than changing the page under the reader.
  useEffect(() => {
    const timer = setInterval(async () => {
      const shown = state.current.plan;
      if (!shown) return;
      try {
        const response = await fetch(`/api/plans/${encodeURIComponent(id)}`);
        if (!response.ok) return;
        const latest = await response.json() as Plan;
        if (latest.hash !== shown.hash || !latest.waiting) setChanged(true);
      } catch { /* the next read asks again */ }
    }, POLL_MS);
    return () => clearInterval(timer);
  }, [id]);

  useEffect(() => {
    guard = { dirty: () => !discarded.current && state.current.dirty, ask: go => setLeaving(() => go) };
    const unload = (event: BeforeUnloadEvent) => { if (!discarded.current && state.current.dirty) event.preventDefault(); };
    window.addEventListener("beforeunload", unload);
    return () => {
      guard = undefined;
      window.removeEventListener("beforeunload", unload);
      if (!returning.heading) returning = { row: id };
    };
  }, [id]);

  const back = () => requestLeave(() => {
    if (openedFromList) { openedFromList = false; history.back(); } else navigate("#plans", true);
  });

  const toggle = (child: string) => {
    setChosen(current => { const next = new Set(current); if (next.has(child)) next.delete(child); else next.add(child); return next; });
    setSave("idle");
  };

  const saveChoices = async () => {
    if (!plan) return;
    setSave("saving");
    try {
      const response = await post(`/api/plans/${encodeURIComponent(id)}/critical`, { hash: plan.hash, critical: children.filter(child => chosen.has(child.id)).map(child => child.id) });
      if (response.status === 409) { setChanged(true); setSave("idle"); return; }
      const reply = await response.json() as Reply;
      if (!response.ok || !reply.done) throw new Error(reply.text);
      setSaved(new Set(chosen));
      setSave("saved");
    } catch {
      setSave("failed");
    }
  };

  const approve = async () => {
    if (!plan) return;
    setConfirming(false);
    setApproval("approving");
    try {
      const response = await post(`/api/plans/${encodeURIComponent(id)}/approve`, { hash: plan.hash });
      if (response.status === 409) { setChanged(true); setApproval("idle"); return; }
      const reply = await response.json() as Reply;
      if (!response.ok || !reply.done) throw new Error(reply.text);
      returning = { heading: true };
      openedFromList = false;
      onDecided(`Plan approved: ${plan.title}`);
      navigate("#plans", true);
    } catch {
      setApproval("failed");
    }
  };

  const sendBack = async () => {
    if (!plan) return;
    if (!note.trim()) { setBlank(true); noteBox.current?.focus(); return; }
    setSending("sending");
    try {
      const response = await post(`/api/plans/${encodeURIComponent(id)}/send-back`, { hash: plan.hash, note });
      if (response.status === 409) { setChanged(true); setSending("idle"); return; }
      const reply = await response.json() as Reply;
      if (!response.ok || !reply.done) throw new Error(reply.text);
      discarded.current = true;
      returning = { heading: true };
      openedFromList = false;
      onDecided();
      navigate("#plans", true);
    } catch {
      setSending("failed");
    }
  };

  useEffect(() => { if (requesting) noteBox.current?.focus(); }, [requesting]);

  const loading = read.state === "loading";
  const busy = save === "saving" || approval === "approving" || sending === "sending";
  const canApprove = !!plan && !dirty && !changed && children.length > 0 && !busy;

  return <main className="min-h-0 flex-1 overflow-y-auto">
    <div className="mx-auto flex max-w-4xl flex-col gap-6 p-5">
      <nav aria-label="Breadcrumb" className="flex flex-wrap items-center gap-2 text-sm text-muted-foreground">
        <Button variant="ghost" size="sm" onClick={back}><ArrowLeft />Back to fleet</Button>
        <span aria-hidden>·</span><span>Plan review</span>
        {plan && <><span aria-hidden>·</span><span className="break-words text-foreground">{plan.title}</span></>}
      </nav>

      {read.state === "failed" ? <Failure onRetry={() => { setRead({ state: "loading" }); void load(false); }}>We couldn't load this plan.</Failure>
        : loading ? <div aria-busy="true" className="flex flex-col gap-3">
          <p className="text-sm text-muted-foreground">Loading plan…</p>
          <div className="h-6 w-1/2 animate-pulse rounded bg-muted" />
          <div className="h-24 animate-pulse rounded-lg bg-muted" />
        </div>
        : plan && <>
          <header className="flex flex-wrap items-center gap-3">
            <h2 className="min-w-0 text-xl font-semibold break-words">{plan.title}</h2>
            <Badge variant="outline" className="border-amber-500/40 text-amber-700 dark:text-amber-300">Needs review</Badge>
          </header>

          {changed && <div role="alert" className="flex flex-wrap items-center gap-3 rounded-lg border border-amber-500/30 bg-amber-500/10 px-4 py-2 text-sm">
            <CircleAlert className="size-4 text-amber-500" />
            <div><p className="font-medium">This plan changed while you were reviewing it.</p><p>Reload to see the latest plan before approving.</p></div>
            <Button variant="outline" size="sm" className="ml-auto" onClick={() => void load(true)}>Reload plan</Button>
          </div>}

          <Section id="plan-children" title="Children and order">
            {children.length === 0 ? <p className="text-sm text-muted-foreground">No children are listed in this plan yet.</p>
              : <ol className="flex flex-col gap-2">
                {children.map((child, index) => <li key={child.id} className="flex flex-wrap items-start gap-3 rounded-lg border bg-card p-3">
                  <div className="min-w-0 flex-1">
                    <p className="text-sm font-medium break-words">{index + 1} · {child.title || child.id}</p>
                    <p className="font-mono text-xs text-muted-foreground">{child.id}</p>
                    {child.note && <p className="mt-1 text-sm break-words text-muted-foreground">{child.note}</p>}
                  </div>
                  <label className="flex items-center gap-2 text-sm">
                    <input type="checkbox" className="size-4 accent-primary" checked={chosen.has(child.id)} disabled={busy}
                      aria-label={`Critical: ${child.title || child.id}`} onChange={() => toggle(child.id)} />
                    Critical
                  </label>
                </li>)}
              </ol>}
          </Section>
          <Section id="plan-approach" title="Approach"><Prose source={plan.approach} empty="" /></Section>
          <Section id="plan-risks" title="Shared risks"><Prose source={plan.risks} empty="No shared risks noted." /></Section>
          <Section id="plan-guides" title="Guides changing"><Prose source={plan.guides} empty="No guides to update." /></Section>

          {requesting && <section aria-labelledby="plan-request" className="flex flex-col gap-2 rounded-lg border p-4">
            <h3 id="plan-request" className="text-base font-semibold">Request changes</h3>
            <label htmlFor="plan-note" className="text-sm">What should change before this plan is ready?</label>
            <textarea id="plan-note" ref={noteBox} value={note} rows={4} placeholder="Describe what needs to change"
              aria-invalid={blank || undefined} aria-describedby={blank ? "plan-note-blank" : undefined}
              onChange={event => { setNote(event.target.value); if (event.target.value.trim()) setBlank(false); }}
              className="w-full rounded-lg border bg-background p-2 text-sm" />
            {blank && <p id="plan-note-blank" className="text-sm text-destructive">Add a note to send this plan back.</p>}
            {sending === "failed" && <p role="alert" className="text-sm text-destructive">We couldn't send this plan back. Your note is still here.</p>}
            <div className="flex flex-wrap gap-2">
              <Button variant="outline" onClick={() => { setRequesting(false); requestButton.current?.focus(); }}>Keep reviewing</Button>
              <Button disabled={sending === "sending"} onClick={() => void sendBack()}>{sending === "failed" ? "Try again" : "Send back for changes"}</Button>
            </div>
          </section>}
        </>}

      <div className="flex flex-col gap-2 border-t pt-4">
        {save === "failed" && <Failure onRetry={() => void saveChoices()}>We couldn't save your critical choices. Your choices are still here.</Failure>}
        {approval === "failed" && <Failure onRetry={() => setConfirming(true)}>We couldn't confirm approval. Check Plans to review before trying again.</Failure>}
        {dirty && <p className="text-sm"><Badge variant="outline" className="mr-2">Unsaved critical choices</Badge>Save your critical choices before approving.</p>}
        {save === "saved" && !dirty && <p role="status" className="text-sm text-emerald-700 dark:text-emerald-300">Critical choices saved</p>}
        <div className="flex flex-wrap items-center gap-2">
          <Button variant="outline" onClick={back}>Back to fleet</Button>
          <span className="flex-1" />
          {plan && !requesting && <Button ref={requestButton} variant="outline" onClick={() => setRequesting(true)}>Request changes</Button>}
          <Button variant="outline" disabled={loading || !dirty || busy} onClick={() => void saveChoices()}>Save changes</Button>
          <Button disabled={loading || !canApprove} onClick={() => setConfirming(true)}>Approve plan</Button>
        </div>
      </div>
    </div>

    <Confirm open={confirming} title="Approve this plan?"
      description={`The ${children.length} children and your critical choices will be recorded.`}
      confirm="Approve plan" onKeep={() => setConfirming(false)} onConfirm={() => void approve()} />
    <Confirm open={leaving !== undefined} title="Leave without saving?" description="Your critical choices will be lost."
      confirm="Discard changes and leave" onKeep={() => setLeaving(undefined)}
      onConfirm={() => { const go = leaving; discarded.current = true; setLeaving(undefined); go?.(); }} />
  </main>;
}
