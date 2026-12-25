import { randomUUID } from "node:crypto";

const PREFIX = "e2eA1";

/** A new root key or password. It also satisfies the password policy of the console. */
export function newSecret(): string {
  return `${PREFIX}-${randomUUID()}`;
}

/** What `newSecret` returns, plus the keys and sessions that EdgeR creates. */
const SECRETS = new RegExp(`${PREFIX}-[0-9a-f-]+|(?:egk_|ses-)[A-Za-z0-9_-]{8,}`, "g");

export function redact(text: string): string {
  return text.replace(SECRETS, "[secret]");
}
