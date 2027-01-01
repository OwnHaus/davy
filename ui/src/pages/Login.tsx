import { useQuery } from "@tanstack/react-query";
import { getRouteApi } from "@tanstack/react-router";
import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { Refused, get, post } from "../api/client";
import type { LoggedIn, Login as LoginBody, Me, SignInOptions } from "../api/types";
import { plural } from "../lib/text";
import { LitWindow } from "../parts/Window";

const route = getRouteApi("/login");

// Safari keeps no Secure cookie on http://localhost, so the login succeeds and
// the next request carries no session. Asking who is logged in tells.
export const NO_COOKIE =
  "Davy logged you in, but this browser did not keep the session cookie. The cookie is Secure, and Safari keeps a Secure cookie only over HTTPS. Open Davy over HTTPS, or use another browser on localhost.";

/** After a login or welcome: go on when the cookie stuck, else say why not. */
export async function enter(next: string): Promise<string | null> {
  try {
    await get<Me>("/me");
  } catch (e) {
    if (e instanceof Refused && e.status === 401) return NO_COOKIE;
    throw e;
  }
  window.location.replace(next);
  return null;
}

/** What a failed login or welcome tells the person. */
export function said(err: unknown): string {
  if (err instanceof Refused && err.status === 429 && err.retryAfter !== null) {
    return `Too many attempts for this e-mail. Try again in ${err.retryAfter} ${plural(err.retryAfter, "second")}.`;
  }
  return err instanceof Error ? err.message : String(err);
}

export function Lone({ title, children }: { title: string; children: ReactNode }) {
  useEffect(() => {
    document.title = `${title} - Davy`;
  }, [title]);
  return (
    <main className="lone">
      <div className="lone-brand">
        <LitWindow />
        <span className="plate">Davy</span>
      </div>
      <h1>{title}</h1>
      {children}
    </main>
  );
}

/** How this Davy signs people in; without an answer, with a password. */
export function useSignIn() {
  return useQuery({
    queryKey: ["sign-in"],
    queryFn: () => get<SignInOptions>("/sign-in").catch((): SignInOptions => ({ provider: null, passwords: true })),
    staleTime: Infinity,
  });
}

export function Login() {
  const { next, failed } = route.useSearch();
  const options = useSignIn();
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const form = new FormData(e.currentTarget);
    const body: LoginBody = { email: String(form.get("email")), password: String(form.get("password")) };
    if (next) body.next = next;
    setBusy(true);
    setProblem(null);
    try {
      const done = await post<LoggedIn>("/login", body);
      setProblem(await enter(done.next));
    } catch (err) {
      setProblem(said(err));
    } finally {
      setBusy(false);
    }
  };

  // Nothing until the page knows how this Davy signs in, so a form that
  // is about to go never shows.
  if (!options.data) return <Lone title="Log in">{null}</Lone>;
  const { provider, passwords } = options.data;
  const start = `/ui/api/oidc/start${next ? `?next=${encodeURIComponent(next)}` : ""}`;

  return (
    <Lone title="Log in">
      {provider ? (
        <>
          <a className="btn primary sso" href={start}>
            Sign in with {provider}
          </a>
          {failed ? (
            <p className="problem sso-problem" role="alert">
              {failure(failed, provider)}
            </p>
          ) : null}
          {passwords ? <p className="hint or">Or with your password</p> : null}
        </>
      ) : null}
      {passwords ? (
        <form className="form" onSubmit={submit}>
          <label htmlFor="email">E-mail</label>
          <input id="email" name="email" type="email" autoComplete="username" required autoFocus={!provider} />
          <label htmlFor="password">Password</label>
          <input id="password" name="password" type="password" autoComplete="current-password" required />
          {problem ? (
            <p className="problem" role="alert">
              {problem}
            </p>
          ) : null}
          <button type="submit" className={provider ? "btn" : "btn primary"} disabled={busy}>
            {busy ? "Logging in" : "Log in"}
          </button>
        </form>
      ) : null}
      <p className="hint">
        No account yet? Someone with shell access runs <code>davy user add you@example.com</code>
        {passwords ? " and sends you the link it prints." : "."}
      </p>
    </Lone>
  );
}

/** What the login page says after the provider sent the browser back. */
function failure(code: string, label: string): string {
  switch (code) {
    case "expired":
      return "That sign-in expired or began in another tab. Try again.";
    case "denied":
      return `${label} did not sign you in.`;
    case "unverified":
      return `${label} has not verified your e-mail.`;
    case "domain":
      return "Your e-mail's domain may not sign in to this Davy.";
    case "unknown":
      return "No one with your e-mail may use this Davy yet. Ask someone with shell access to run davy user add.";
    case "role":
      return `Your ${label} account has no role that lets you into Davy. Ask whoever runs ${label} for one.`;
    case "linked":
      return `Your e-mail already signs in with another ${label} account.`;
    case "provider":
      return `Davy could not reach ${label}. Try again, or check the server log.`;
    case "busy":
      return "Too many sign-ins at once. Try again in a moment.";
    case "ended":
      return `${label} ended your session while you signed in. Try again.`;
    default:
      return `${label} sent a sign-in Davy could not check. The server log says why.`;
  }
}
