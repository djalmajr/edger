//   node --test tools/coverage/operations.test.mjs
import assert from "node:assert/strict"
import { test } from "node:test"
import { itemsOf, operationsOf, readOperations, usesOf } from "./operations.mjs"

const router = (routes) => `pub fn router(state: S) -> R {\n    Router::new()\n        ${routes}\n}\n\nfn after() {}\n`

test("lists each method of each route, and not the layers", () => {
  const source = router('.route("/a/{id}", get(read).put(write).layer(DefaultBodyLimit::max(1)))\n        // .route("/old", get(read))\n        .route(\n            "/b/{*path}",\n            any(call),\n        )')
  assert.deepEqual(operationsOf(source), ["GET /a/{id}", "PUT /a/{id}", "ANY /b/{*path}"])
})

for (const route of [
  '.route("/a", on(MethodFilter::POST, write))',
  '.route("/a", get(read).on(MethodFilter::POST, write))',
  '.route("/a", methods)',
  ".route(PATH, post(write))",
  '.route_service("/a", write)',
  ".merge(other())",
  '.route("/a", get(read)).nest("/b", other)',
])
  test(`a route declared in an unknown way is an error: ${route}`, () => assert.throws(() => operationsOf(router(route))))

test("the router of the product can be read, and each route has its files", () => {
  const items = itemsOf(readOperations())
  const ids = items.map(({ id }) => id)
  assert.equal(new Set(ids).size, ids.length)
  for (const id of ["GET /api/admin/session", "DELETE /api/admin/workers/{name}", "ANY /api/admin/workers/{name}/invoke/{*path}", "PUT /api/admin/workers/{name}/database"]) assert.ok(ids.includes(id), id)
  assert.ok(items.every(({ files }) => files.length > 1))
})

test("a route of no area is an error", () => assert.throws(() => itemsOf(router('.route("/api/admin/new-thing", get(read))')), /in no area/))

const LIST = ["GET /a", "POST /a", "ANY /call"]
const uses = (...lines) => usesOf(lines, LIST).map((line) => JSON.parse(line))

test("keeps the status as it was, so a refusal is not a success", () => {
  assert.deepEqual(uses("GET /a 200", "GET /a 403", "GET /a 403", "GET /a 503"), [
    { surface: "operation", id: "GET /a", outcome: "200" },
    { surface: "operation", id: "GET /a", outcome: "403" },
    { surface: "operation", id: "GET /a", outcome: "503" },
  ])
})

test("HEAD is the GET of the route, and any method is the one item of `any`", () => {
  assert.deepEqual(uses("HEAD /a 200", "PATCH /call 201").map(({ id }) => id), ["ANY /call", "GET /a"])
})

test("a method that the route does not have is no use, and the next line still counts", () => {
  assert.deepEqual(uses("DELETE /a 405", "PUT /a 503", "POST /a 201"), [{ surface: "operation", id: "POST /a", outcome: "201" }])
})

test("a use outside the list, or a line that is not one, is an error", () => {
  assert.throws(() => uses("GET /b 200"), /not in the list/)
  assert.throws(() => uses("GET /a 200 more"), /cannot be read/)
})
