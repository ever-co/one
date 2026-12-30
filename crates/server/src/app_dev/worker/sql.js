// The gate and binding name remain in the private workerd extension.
// A statement is a value. Preparing or binding it never touches the database.
export default ({ GATE, NAME }) => {
  const commands = new WeakMap();
  async function batch(statements) {
    if (!Array.isArray(statements) || !statements.length || statements.length > 32)
      throw new TypeError("expected 1 to 32 prepared statements");
    const body = statements.map(stmt => {
      if (!commands.has(stmt)) throw new TypeError("expected a statement from this database");
      return commands.get(stmt);
    });
    const res = await GATE.fetch("http://local/v1/" + NAME + "/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body)
    });
    if (!res.ok) {
      const error = new Error("local SQL request refused");
      error.status = res.status;
      throw error;
    }
    return await res.json();
  }
  function statement(sql, args) {
    if (typeof sql !== "string" || !sql.trim()) throw new TypeError("expected SQL text");
    const stmt = Object.freeze({
      bind(...values) {
        for (const v of values) {
          if (v === null || typeof v === "string" || typeof v === "boolean") continue;
          if (typeof v === "number" && Number.isFinite(v) &&
              (!Number.isInteger(v) || Number.isSafeInteger(v))) continue;
          throw new TypeError("expected a string, safe number, boolean or null");
        }
        return statement(sql, values);
      },
      async run() { return (await batch([stmt]))[0]; },
      async all() { return (await batch([stmt]))[0]; },
      async first(column) {
        const [row] = (await stmt.all()).results;
        if (!row) return null;
        if (column === undefined) return row;
        if (!Object.hasOwn(row, column)) throw new TypeError("unknown result column");
        return row[column];
      }
    });
    commands.set(stmt, { sql, args });
    return stmt;
  }
  return Object.freeze({ prepare: sql => statement(sql, []), batch });
};
