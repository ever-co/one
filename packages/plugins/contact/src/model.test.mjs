// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  contactHref,
  contactReason,
  emptyForm,
  fieldOfProblem,
  leadBody,
  MAX_REASON,
  parseCount,
  RATE_LIMITED,
  receivedMessage,
  splitName,
  validateLead,
} from "./model.ts";

const filled = () => ({
  ...emptyForm(),
  first_name: " Ada ",
  last_name: "Lovelace",
  email: "ada@example.com",
  company: "Analytical Engines",
  employees: "1,200",
  servers: "",
  kubernetes: true,
  message: " We need SSO and an SLA. ",
});

test("the reason is free-form, capped, and Enterprise by default", () => {
  assert.equal(contactReason(undefined), "Enterprise");
  assert.equal(contactReason("   "), "Enterprise");
  assert.equal(contactReason(" Startup program "), "Startup program");
  assert.equal(contactReason(["Partners", "x"]), "Partners");
  assert.equal(Array.from(contactReason("é".repeat(100))).length, MAX_REASON);
  assert.equal(contactHref(), "/contact?reason=Enterprise");
  assert.equal(contactHref("A & B"), "/contact?reason=A%20%26%20B");
});

test("counts are whole numbers from 0 to 10 million", () => {
  assert.equal(parseCount(""), 0);
  assert.equal(parseCount(" 42 "), 42);
  assert.equal(parseCount("1,200"), 1200);
  assert.equal(parseCount("10 000 000"), 10_000_000);
  assert.equal(parseCount("10000001"), null);
  assert.equal(parseCount("-1"), null);
  assert.equal(parseCount("1.5"), null);
  assert.equal(parseCount("lots"), null);
});

test("the form follows the server's limits", () => {
  assert.deepEqual(validateLead(filled()), {});
  const errors = validateLead({
    ...emptyForm(),
    email: "not an email",
    first_name: "x".repeat(101),
    employees: "many",
    message: "m".repeat(5001),
  });
  assert.match(errors.first_name, /100/);
  assert.match(errors.last_name, /last name/);
  assert.match(errors.email, /valid email/);
  assert.match(errors.company, /company/);
  assert.match(errors.employees, /0 to 10,000,000/);
  assert.equal(errors.servers, undefined);
  assert.match(errors.message, /5,000/);
});

test("the body is trimmed, with counts as numbers", () => {
  assert.deepEqual(leadBody(filled(), "Enterprise"), {
    reason: "Enterprise",
    first_name: "Ada",
    last_name: "Lovelace",
    email: "ada@example.com",
    company: "Analytical Engines",
    employees: 1200,
    servers: 0,
    kubernetes: true,
    message: "We need SSO and an SLA.",
  });
});

test("server refusals land on their field", () => {
  assert.equal(fieldOfProblem("names are 1–100 characters"), "first_name");
  assert.equal(fieldOfProblem("a valid email is required"), "email");
  assert.equal(fieldOfProblem("the company is 1–200 characters"), "company");
  assert.equal(fieldOfProblem("the message is 1–5000 characters"), "message");
  assert.equal(fieldOfProblem("counts are 0–10,000,000"), "employees");
  assert.equal(fieldOfProblem("something else"), null);
});

test("copy", () => {
  assert.deepEqual(splitName("Ada King Lovelace"), {
    first_name: "Ada King",
    last_name: "Lovelace",
  });
  assert.deepEqual(splitName("Ada"), { first_name: "Ada", last_name: "" });
  assert.deepEqual(splitName(""), { first_name: "", last_name: "" });
  assert.match(
    receivedMessage("Enterprise", "ada@example.com"),
    /^Your Enterprise request has been received/,
  );
  assert.match(RATE_LIMITED, /Several requests were sent in the last hour/);
});
