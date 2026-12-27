// @vitest-environment jsdom
// The accessibility check (spec 007 decision 4): every kit component, composed the way pages
// compose them, is run through axe-core. A page and the sign-in layout are judged as whole
// documents, so the page-level rules run too. Colour contrast is left out because jsdom computes
// no styles; the design tokens are checked for contrast in `@ever-one/tokens`.
import { cleanup, render } from "@solidjs/testing-library";
import axe from "axe-core";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  Alert,
  AuthLayout,
  Avatar,
  Badge,
  Button,
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  CodeView,
  ConfirmByName,
  CopyAsCli,
  Copyable,
  Dialog,
  EmptyState,
  Field,
  Input,
  Kbd,
  LegalNotice,
  NativeSelect,
  PageHeader,
  Separator,
  Skeleton,
  Spinner,
  StatTile,
  StatusChip,
  Switch,
  Table,
  TabPanel,
  Tabs,
  Td,
  Textarea,
  THead,
  Th,
  Tr,
} from "./index";

// axe's first run in a busy test process takes seconds (the app's page tests allow the same).
vi.setConfig({ testTimeout: 30_000 });

// jsdom lays nothing out, so nothing sits at any point. axe asks (to tell whether a modal covers
// the page); without an answer the rules that ask throw, and axe files them as incomplete.
document.elementFromPoint ??= () => null;
document.elementsFromPoint ??= () => [];

/**
 * The violations axe finds in `root`, as `rule: target` lines a failure reads easily, plus every
 * rule that could not run: axe files a rule that throws as incomplete, which would pass in silence.
 */
async function violations(root: Element | Document): Promise<string[]> {
  const page = root === document;
  const result = await axe.run(root, {
    rules: {
      // jsdom has no layout or computed colours.
      "color-contrast": { enabled: false },
      // A fragment under test is not a whole page with landmarks; a page is.
      region: { enabled: page },
    },
  });
  const failed = result.incomplete.flatMap((r) =>
    r.error ? [`${r.id} could not run: ${r.error.message}`] : [],
  );
  return [
    ...failed,
    ...result.violations.flatMap((v) =>
      v.nodes.map((n) => `${v.id}: ${n.target.join(" ")} — ${v.help}`),
    ),
  ];
}

describe("accessibility", () => {
  afterEach(cleanup);
  // A whole page is judged as the document `index.html` makes: with a language and a title.
  document.documentElement.lang = "en";
  document.title = "Ever One";

  it("a page built from the kit has no axe violations", async () => {
    const { container } = render(() => (
      <main>
        <PageHeader
          title="Projects"
          description="Everything in this team."
          local="0 ui"
          actions={<Button>New project</Button>}
        />
        <Alert tone="warning" title="Connect a Git host first">
          Projects live in your own repositories.
        </Alert>
        <div>
          <StatTile label="Projects" value="3" />
          <Badge tone="success">Live</Badge>
          <Avatar name="Ana Lopez" />
          <Kbd>⌘K</Kbd>
          <Spinner />
          <Skeleton class="h-4 w-20" />
        </div>
        <Separator />
        <Card>
          <CardHeader>
            <CardTitle>Settings</CardTitle>
            <CardDescription>Defaults for new projects.</CardDescription>
          </CardHeader>
          <CardContent>
            <form>
              <Field label="Name" for="name" hint="Also the repository name.">
                <Input id="name" />
              </Field>
              <Field label="Visibility" for="visibility">
                <NativeSelect id="visibility">
                  <option value="private">Private</option>
                  <option value="public">Public</option>
                </NativeSelect>
              </Field>
              <Field label="Notes" for="notes" error="Too long">
                <Textarea id="notes" />
              </Field>
              <Switch checked={false} onChange={() => {}} label="Live tail" />
              <Button type="submit">Save</Button>
            </form>
          </CardContent>
        </Card>
        <Tabs
          value="create"
          onChange={() => {}}
          tabs={[
            { value: "create", label: "Create new" },
            { value: "import", label: "Import" },
          ]}
        >
          <TabPanel value="create">Create a repository.</TabPanel>
          <TabPanel value="import">Import one.</TabPanel>
        </Tabs>
        <Table>
          <THead>
            <tr>
              <Th>Started</Th>
              <Th>State</Th>
            </tr>
          </THead>
          <tbody>
            <Tr>
              <Td>Today</Td>
              <Td>Running</Td>
            </Tr>
          </tbody>
        </Table>
        <EmptyState title="No projects yet" description="Create one to start." />
      </main>
    ));
    expect(container.querySelector("main")).not.toBeNull();
    // The whole document, so the page-level rules run: one `main`, an `h1`, all content inside
    // landmarks.
    expect(await violations(document)).toEqual([]);
  });

  it("the sign-in layout has no axe violations", async () => {
    const { container } = render(() => (
      <AuthLayout title="Sign in" subtitle="We email you a link.">
        <form>
          <Field label="Email" for="email">
            <Input id="email" type="email" />
          </Field>
          <Button type="submit">Email me a link</Button>
        </form>
        <LegalNotice
          links={{
            terms_url: "https://example.com/terms",
            privacy_url: "https://example.com/privacy",
          }}
        />
      </AuthLayout>
    ));
    expect(container.querySelector("h1")?.textContent).toBe("Sign in");
    // A page of its own (sign-in renders outside the shell), so judged as the whole document.
    expect(await violations(document)).toEqual([]);
  });

  it("an open dialog has no axe violations", async () => {
    render(() => (
      <Dialog
        open
        onOpenChange={() => {}}
        title="Delete project"
        description="Type the slug to confirm."
        footer={<Button>Delete</Button>}
      >
        <Field label="Slug" for="slug">
          <Input id="slug" />
        </Field>
      </Dialog>
    ));
    expect(await violations(document.body)).toEqual([]);
  });

  it("a hosting page built from the kit has no axe violations", async () => {
    render(() => (
      <main>
        <PageHeader title="web" description="An app in production." />
        <div>
          <StatusChip domain="resource" state="pending-target" />
          <StatusChip domain="program" state="running" />
          <StatusChip tone="progress" label="Converging" detail="1/2" />
          <Copyable value="res_01HZX" label="resource id" />
        </div>
        <CodeView
          label="Spec"
          value={{ image: "ghcr.io/acme/web:1", env: { A: "1" }, ports: [8080], volumes: [] }}
        />
        <CodeView label="Output" text="listening on :8080" />
        <CopyAsCli command="ever-one resources get res_01HZX" />
        <EmptyState
          title="No releases yet"
          description="A release appears with the first deploy."
          action={<Button>Deploy</Button>}
          local="ever-one resources get res_01HZX"
          docs={{ page: "platform/resources" }}
        />
      </main>
    ));
    expect(await violations(document)).toEqual([]);
  });

  it("an open typed-name confirmation has no axe violations", async () => {
    render(() => (
      <ConfirmByName
        open
        onOpenChange={() => {}}
        title="Delete web?"
        name="web"
        cli="ever-one resources delete res_01HZX"
        onConfirm={() => true}
      >
        <p>It can be restored for 7 days.</p>
      </ConfirmByName>
    ));
    expect(await violations(document.body)).toEqual([]);
  });
});
