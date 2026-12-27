/**
 * The form of a step's `with` or a trigger's `filter`, generated from the kind's JSON Schema
 * (plan §8: string, number, boolean, enum, object and string arrays). A property of any other
 * shape (a condition, a list of objects, a union) is a JSON field: the editor shows it as text.
 */

import { isObject, type Json, pointer } from "./document";

export type FieldKind = "string" | "number" | "boolean" | "enum" | "object" | "strings" | "json";

export interface FormField {
  /** The property's name. */
  name: string;
  /** Where its value is, as a JSON pointer below the form's object (`/http/url`). */
  path: string;
  /** The schema's `title`, else the name in words (`commit_short` is "Commit short"). */
  label: string;
  kind: FieldKind;
  required: boolean;
  description?: string;
  /** An `enum` field's choices, in the schema's order. */
  values?: Json[];
  default?: Json;
  /** A string's `format` (`uri`, …). */
  format?: string;
  /** A number's bounds. */
  minimum?: number;
  maximum?: number;
  /** An object field's own fields. */
  fields?: FormField[];
}

/** How deep object fields nest before the rest is a JSON field. */
const MAX_DEPTH = 8;

/** `commit_short` → "Commit short". */
export function words(name: string): string {
  const spaced = name.replaceAll(/[_-]+/g, " ").trim();
  return spaced.length === 0 ? name : `${spaced[0]?.toUpperCase()}${spaced.slice(1)}`;
}

/** The one type a schema names (`["string", "null"]` is a string), if it names one. */
function typeOf(schema: { [key: string]: unknown }): string | undefined {
  const type = schema.type;
  if (typeof type === "string") return type;
  if (Array.isArray(type)) {
    const named = type.filter((t) => t !== "null");
    return named.length === 1 && typeof named[0] === "string" ? named[0] : undefined;
  }
  return undefined;
}

function fieldOf(
  name: string,
  schema: unknown,
  at: string[],
  required: boolean,
  depth: number,
): FormField {
  const path = [...at, name];
  const field: FormField = {
    name,
    path: pointer(path),
    label: words(name),
    kind: "json",
    required,
  };
  if (!isObject(schema)) return field;
  if (typeof schema.title === "string") field.label = schema.title;
  if (typeof schema.description === "string") field.description = schema.description;
  if (schema.default !== undefined) field.default = schema.default as Json;
  const type = typeOf(schema);
  if (Array.isArray(schema.enum)) {
    field.kind = "enum";
    field.values = schema.enum as Json[];
  } else if (schema.const !== undefined) {
    field.kind = "enum";
    field.values = [schema.const as Json];
  } else if (type === "string") {
    field.kind = "string";
    if (typeof schema.format === "string") field.format = schema.format;
  } else if (type === "integer" || type === "number") {
    field.kind = "number";
    if (typeof schema.minimum === "number") field.minimum = schema.minimum;
    if (typeof schema.maximum === "number") field.maximum = schema.maximum;
  } else if (type === "boolean") {
    field.kind = "boolean";
  } else if (type === "array" && isObject(schema.items) && typeOf(schema.items) === "string") {
    field.kind = "strings";
  } else if (type === "object" && isObject(schema.properties) && depth < MAX_DEPTH) {
    field.kind = "object";
    field.fields = fieldsOf(schema, path, depth + 1);
  }
  return field;
}

function fieldsOf(schema: { [key: string]: unknown }, at: string[], depth: number): FormField[] {
  const properties = isObject(schema.properties) ? schema.properties : {};
  const required = Array.isArray(schema.required) ? schema.required : [];
  return Object.entries(properties).map(([name, property]) =>
    fieldOf(name, property, at, required.includes(name), depth),
  );
}

/**
 * The fields of an object schema, in the schema's order. A schema without `properties` (any
 * object) has none: the editor shows the whole value as JSON.
 */
export function formOf(schema: Json): FormField[] {
  return isObject(schema) ? fieldsOf(schema, [], 0) : [];
}
