// Stands in for a backend, for OpenRouter and for an MCP server.
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";

export interface Mock {
  url: string;
  /** Answers the requests that wait, which hold a slot until then. */
  release(): void;
  close(): Promise<void>;
}

const usage = { prompt_tokens: 20, completion_tokens: 5, total_tokens: 25 };

export async function startMock(): Promise<Mock> {
  let waiting: (() => void)[] = [];
  const server: Server = createServer((request, response) => {
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const send = (status: number, value: unknown) => {
        response.writeHead(status, { "content-type": "application/json" });
        response.end(JSON.stringify(value));
      };
      if (request.url === "/health") return send(200, {});
      if (!request.url?.endsWith("/chat/completions")) return send(404, {});
      const answer = () =>
        send(200, {
          id: "chatcmpl-1",
          object: "chat.completion",
          created: 0,
          model: "mock",
          choices: [
            {
              index: 0,
              message: { role: "assistant", content: "Hello." },
              finish_reason: "stop",
            },
          ],
          usage,
        });
      // A message with "wait" is answered only when the test says so.
      if (body.includes("wait")) waiting.push(answer);
      else answer();
    });
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const release = () => {
    for (const answer of waiting) answer();
    waiting = [];
  };
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    release,
    close: () => {
      release();
      server.closeAllConnections();
      return new Promise((done) => server.close(() => done()));
    },
  };
}
