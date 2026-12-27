import { type JSX, Show } from "solid-js";

/** The two documents, as `GET /v1/auth/providers` names them. Absent: the deployment has not said. */
export interface LegalLinks {
  terms_url?: string;
  privacy_url?: string;
}

/**
 * What going on means: agreement to the deployment's own Terms, and its Privacy Policy. Each one is
 * named only with an address to read it at, so nobody is told they agree to a page they cannot open.
 */
export function LegalNotice(props: { links?: LegalLinks }) {
  const terms = () => props.links?.terms_url;
  const privacy = () => props.links?.privacy_url;
  return (
    <Show when={terms() || privacy()}>
      <p class="text-xs text-muted-foreground">
        By continuing you{" "}
        <Show when={terms()}>
          {(url) => (
            <>
              agree to the <DocumentLink href={url()}>Terms</DocumentLink>
            </>
          )}
        </Show>
        <Show when={terms() && privacy()}> and </Show>
        <Show when={privacy()}>
          {(url) => (
            <>
              acknowledge the <DocumentLink href={url()}>Privacy Policy</DocumentLink>
            </>
          )}
        </Show>
        .
      </p>
    </Show>
  );
}

/** Opens beside the form, so reading does not lose what was typed in it. */
function DocumentLink(props: { href: string; children: JSX.Element }) {
  return (
    <a
      href={props.href}
      target="_blank"
      rel="noreferrer"
      class="underline underline-offset-4 hover:text-foreground"
    >
      {props.children}
      <span class="sr-only"> (opens in a new tab)</span>
    </a>
  );
}
