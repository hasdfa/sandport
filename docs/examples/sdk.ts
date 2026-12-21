// Run with Bun and @platinum-dev/sdk@0.13.7. Use the same SANDPORT_KEY as the server.
import { Platinum } from "@platinum-dev/sdk";
import assert from "node:assert/strict";

const token = process.env.SANDPORT_KEY;
if (!token) throw new Error("Set SANDPORT_KEY to the service key used by Sandport");
const client = new Platinum({
  url: process.env.SANDPORT_URL || "http://127.0.0.1:8787",
  token,
  regionalRouting: false,
});

const sandbox = await client.sandboxes.create({ template: "default", ttl_seconds: 300 });
try {
  const file = "/workspace/hello.txt";
  const result = await sandbox.exec(`echo Hello from Sandport > ${file}`);
  result.check();
  const contents = await sandbox.files.read(file);
  assert.equal(new TextDecoder().decode(contents), "Hello from Sandport\n");
  console.log(`Verified ${file}`);
} finally {
  await sandbox.delete();
}
