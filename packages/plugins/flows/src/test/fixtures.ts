/// <reference types="node" />
// The fixtures the server writes, read by the tests (found from this file, wherever they run).

import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { type FlowDocument, readDocument } from "../document";

const FIXTURES = fileURLToPath(
  new URL("../../../../../crates/contracts/flow/fixtures", import.meta.url),
);

export interface CanonicalFixture {
  name: string;
  /** The document as written. */
  input: unknown;
  /** The server's canonical bytes. */
  canonical: Buffer;
}

/** Every `<name>.json` of `fixtures/canonical/` with its `<name>.canonical.json`. */
export function canonicalFixtures(): CanonicalFixture[] {
  const dir = join(FIXTURES, "canonical");
  return readdirSync(dir)
    .filter((f) => f.endsWith(".json") && !f.endsWith(".canonical.json") && f !== "hashes.json")
    .sort()
    .map((file) => {
      const name = file.slice(0, -".json".length);
      return {
        name,
        input: JSON.parse(readFileSync(join(dir, file), "utf8")),
        canonical: readFileSync(join(dir, `${name}.canonical.json`)),
      };
    });
}

/** `hashes.json`: each fixture's hash. */
export function fixtureHashes(): { [name: string]: string } {
  return JSON.parse(readFileSync(join(FIXTURES, "canonical", "hashes.json"), "utf8"));
}

/** `placeholders.json`, which the server's validator writes. */
export function placeholderFixture(): unknown {
  return JSON.parse(readFileSync(join(FIXTURES, "placeholders.json"), "utf8"));
}

/**
 * A document the server's reader refuses, with how many problems it reports and the code and path
 * of its first.
 */
export interface RefusedCase {
  name: string;
  document: unknown;
  count: number;
  code: string;
  path: string;
}

/** A document the server's reader reads, with its canonical text. */
export interface ReadCase {
  name: string;
  document: unknown;
  canonical: string;
}

/** `refusals.json`, which the server's reader writes: what it refuses, where, and what it reads. */
export function refusalFixture(): {
  refused: RefusedCase[];
  read: ReadCase[];
} {
  return JSON.parse(readFileSync(join(FIXTURES, "refusals.json"), "utf8"));
}

/** A document as the list writes it back, with the server validator's problems (none: it saves). */
export interface ListWriteCase {
  name: string;
  document: unknown;
  problems: { code: string; path: string }[];
}

/** `list-writes.json`, which the server's validator writes. */
export function listWritesFixture(): ListWriteCase[] {
  return JSON.parse(readFileSync(join(FIXTURES, "list-writes.json"), "utf8")).cases;
}

/** Reads `value` as a document, failing the test with the problems when it is not one. */
export function documentOf(value: unknown): FlowDocument {
  const read = readDocument(value);
  if (!read.ok) throw new Error(`not a document: ${JSON.stringify(read.problems)}`);
  return read.document;
}
