// The page for holders of an API key. The browser asks for the key and sends it with every request.

import { apiDocs, h } from "./dom.js";
import { usageReport } from "./usage-report.js";

const user = h("span", { class: "user" });
const main = h("main", {}, h("h1", {}, "Usage"));
document.getElementById("app").replaceChildren(
  h("header", {}, h("span", { class: "brand grow" }, "llama-lb"), apiDocs(), user), main);

await usageReport(main, {
  params: new URLSearchParams(location.hash.slice(1)),
  remember: (filters) => history.replaceState(null, "", `#${new URLSearchParams(filters)}`),
  signal: new AbortController().signal,
  who: (name) => { user.textContent = name; },
  refused: "Your key may not use this model.",
});
