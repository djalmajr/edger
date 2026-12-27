// The module of EdgeR that applies the migrations of a D1 database (EDG-163).
// Only EdgeR calls it, before the app starts. A batch is one transaction: the
// statements of a file and its row are there together, or none of them is.
const quoted = (name) => `"${name.replaceAll('"', '""')}"`;

export default {
  async fetch(request, env) {
    const { db, table, name, sql } = await request.json();
    const database = env[db];
    const control = quoted(table);
    try {
      if (name === undefined) {
        // As `wrangler d1 migrations apply` creates it.
        await database
          .prepare(
            `CREATE TABLE IF NOT EXISTS ${control}(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL)`,
          )
          .run();
        const { results } = await database.prepare(`SELECT name FROM ${control} ORDER BY id`).all();
        return Response.json({ names: results.map((row) => String(row.name)) });
      }
      await database.batch([
        ...sql.map((piece) => database.prepare(piece)),
        database.prepare(`INSERT INTO ${control} (name) VALUES (?)`).bind(name),
      ]);
      return Response.json({ names: [name] });
    } catch (error) {
      return Response.json({ error: String(error?.message ?? error) });
    }
  },
};
