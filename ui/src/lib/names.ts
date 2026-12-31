// What to call backends and models: their display names, or else their ids.

export interface Named {
  id?: string;
  name?: string;
  display_name?: string | null | undefined;
}

/** Models have their name as the id. */
const idOf = (item: Named) => item.id ?? item.name ?? "";

export const nameOf = (item: Named): string => item.display_name ?? idOf(item);

/** Finds the name for an id. Old data can have ids of entries that are gone. */
export function namer(items: Named[]): (id: string) => string {
  const names = new Map(items.map((item) => [idOf(item), nameOf(item)]));
  const shown = new Set(names.values());
  return (id) => names.get(id) ?? (shown.has(id) ? `${id} (deleted)` : id);
}
