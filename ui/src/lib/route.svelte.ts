/** The page and its filters, from a hash such as `#logs?status=error`. */
class Route {
  hash = $state(location.hash);
  /** Grows with every move to a page, which then starts anew. */
  visit = $state(0);

  constructor() {
    window.addEventListener("hashchange", () => {
      this.hash = location.hash;
      this.visit++;
    });
  }

  get name(): string {
    return this.hash.slice(1).split("?")[0]!;
  }

  get params(): URLSearchParams {
    return new URLSearchParams(this.hash.slice(1).split("?")[1]);
  }

  /** Keeps filters in the URL without opening the page again. */
  remember(name: string, values: object): void {
    const set = Object.entries(values).filter(([, value]) => value);
    const search = new URLSearchParams(set).toString();
    history.replaceState(null, "", `#${name}${search ? `?${search}` : ""}`);
  }
}

export const route = new Route();
