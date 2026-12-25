import { createHash } from "node:crypto";

import { describe, expect, it } from "vitest";

import { deterministicZip } from "./zip";

const bytesOf = async (archive: Blob) =>
  new Uint8Array(await archive.arrayBuffer());

describe("deterministicZip", () => {
  // The hashes come from the code before the archive was made of parts.
  it("makes the same bytes as always", async () => {
    const hash = async (files: Record<string, string>) =>
      createHash("sha256")
        .update(await bytesOf(deterministicZip(files)))
        .digest("hex");
    expect(
      await hash({
        "manifest.yaml":
          'name: app\nversion: "1.0.0"\nentrypoint: index.html\n',
        "index.html": "<h1>Olá, EdgeR</h1>\n",
        "assets/ação.js": "export {};\n",
        "empty.txt": "",
      }),
    ).toBe("8a3914b94eaeb4efc73350753e65d894832733e0dad89e7e216e020c869b68b3");
    expect(await hash({})).toBe(
      "8739c76e681f900923b900c9df0ef75cf421d39cabb54650c4b9ad19b6a76d85",
    );
  });

  it("holds a file of 5 MB, with a file after it", async () => {
    const size = 5 * 1024 * 1024;
    const archive = await bytesOf(
      deterministicZip({ "big.txt": "x".repeat(size), "z.txt": "end" }),
    );
    // Per file 30 + 46 bytes and twice its name, and 22 at the end.
    expect(archive).toHaveLength(size + 3 + 2 * 76 + 2 * (7 + 5) + 22);
    const text = new TextDecoder().decode(archive.subarray(37 + size));
    expect(text.slice(30, 38)).toBe("z.txtend");
    expect(archive.subarray(37, 37 + size).every((byte) => byte === 120)).toBe(
      true,
    );
  });
});
