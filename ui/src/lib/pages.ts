// Pages by the first part of the URL's hash. The rest of it are their filters.

import type { Component } from "svelte";

import type { IconName } from "../components/Icon.svelte";
import Account from "../pages/Account.svelte";
import Backends from "../pages/Backends.svelte";
import Dashboard from "../pages/Dashboard.svelte";
import Keys from "../pages/Keys.svelte";
import Logs from "../pages/Logs.svelte";
import McpServers from "../pages/McpServers.svelte";
import Models from "../pages/Models.svelte";
import MyKeys from "../pages/MyKeys.svelte";
import OpenRouter from "../pages/OpenRouter.svelte";
import Performance from "../pages/Performance.svelte";
import Settings from "../pages/Settings.svelte";
import Slots from "../pages/Slots.svelte";
import Usage from "../pages/Usage.svelte";
import Users from "../pages/Users.svelte";
import type { User } from "./types.ts";

export interface PageProps {
  user: User;
  params: URLSearchParams;
  remember: (values: object) => void;
}

export interface Page {
  id: string;
  title: string;
  icon: IconName;
  // Each page takes what it needs of `PageProps`.
  component: Component<any>;
  /** They are for admins, unless this says otherwise. */
  roles?: User["role"][];
}

const PAGES: Page[] = [
  {
    id: "dashboard",
    title: "Dashboard",
    icon: "dashboard",
    component: Dashboard,
  },
  {
    id: "performance",
    title: "Performance",
    icon: "performance",
    component: Performance,
  },
  { id: "slots", title: "Slot usage", icon: "slots", component: Slots },
  { id: "backends", title: "Backends", icon: "backends", component: Backends },
  { id: "models", title: "Models", icon: "models", component: Models },
  { id: "keys", title: "API keys", icon: "keys", component: Keys },
  { id: "users", title: "Users", icon: "users", component: Users },
  {
    id: "my-keys",
    title: "My keys",
    icon: "keys",
    component: MyKeys,
    roles: ["admin", "standard"],
  },
  {
    id: "usage",
    title: "Usage",
    icon: "performance",
    component: Usage,
    roles: ["standard"],
  },
  {
    id: "openrouter",
    title: "OpenRouter",
    icon: "openrouter",
    component: OpenRouter,
  },
  {
    id: "mcp-servers",
    title: "MCP servers",
    icon: "mcp",
    component: McpServers,
  },
  { id: "logs", title: "Request log", icon: "logs", component: Logs },
  { id: "settings", title: "Settings", icon: "settings", component: Settings },
  {
    id: "account",
    title: "Account",
    icon: "account",
    component: Account,
    roles: ["admin", "standard"],
  },
];

/** The pages of a role. The first one is where its users start. */
export const pagesOf = (role: User["role"]) =>
  PAGES.filter(({ roles = ["admin"] }) => roles.includes(role));
