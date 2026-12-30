import { usageReport } from "../usage-report.js";

/** The same as the page for holders of an API key, but over all keys of the user. */
export function usage(main, { params, remember, signal }) {
  return usageReport(main, { path: "my/usage/", params, remember, signal, refused: "You may not use this model." });
}
