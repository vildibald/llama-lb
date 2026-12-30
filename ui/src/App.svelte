<script lang="ts">
  import { onMount } from "svelte";

  import Icon from "./components/Icon.svelte";
  import Message from "./components/Message.svelte";
  import Sidebar from "./components/Sidebar.svelte";
  import { api, ApiError, explain, SIGNED_OUT } from "./lib/api.ts";
  import { pagesOf } from "./lib/pages.ts";
  import { route } from "./lib/route.svelte.ts";
  import { takeSsoError } from "./lib/sso.ts";
  import type { User } from "./lib/types.ts";
  import Login from "./pages/Login.svelte";

  let user = $state.raw<User | null>(null);
  /** Unset while it is not known yet whether someone is logged in. */
  let login = $state.raw<{ note?: string } | null>(null);
  /** Only matters on small screens. */
  let menu = $state(false);

  const pages = $derived(user ? pagesOf(user.role) : []);
  const page = $derived(pages.find(({ id }) => id === route.name) ?? pages[0]);

  async function start() {
    try {
      user = await api<User>("me");
      login = null;
    } catch (error) {
      if (!(error instanceof ApiError) || error.status !== 401) {
        login = { note: explain(error) };
      } else login ??= {};
      throw error;
    }
  }

  function signedOut() {
    if (!user) return;
    user = null;
    menu = false;
    login = { note: "Your session has ended." };
  }

  onMount(() => {
    window.addEventListener(SIGNED_OUT, signedOut);
    start().catch(() => {});
    return () => window.removeEventListener(SIGNED_OUT, signedOut);
  });
</script>

<svelte:head>
  <title>{page ? page.title : "Log in"} · llama-lb</title>
</svelte:head>

{#if user && page}
  <div class="layout">
    <Sidebar {pages} current={page.id} {user} bind:open={menu} />
    <div class="content">
      <div class="topbar">
        <button
          type="button"
          class="icon"
          aria-label="Open the menu"
          onclick={() => (menu = true)}
        >
          <Icon name="menu" />
        </button>
        <span class="brand">llama-lb</span>
      </div>
      <main id="main" tabindex="-1">
        {#key `${route.visit} ${page.id}`}
          {const sso = $derived(takeSsoError())}
          <h1>{page.title}</h1>
          {#if sso}<Message kind="error" text={sso} />{/if}
          <page.component
            {user}
            params={route.params}
            remember={(values: object) => route.remember(page.id, values)}
          />
        {/key}
      </main>
    </div>
  </div>
{:else if login}
  <Login done={start} note={login.note} />
{/if}

<style>
  .layout {
    display: grid;
    grid-template-columns: 15rem minmax(0, 1fr);
    height: 100dvh;
  }

  .content {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
  }

  main {
    flex: 1;
    overflow: auto;
  }

  .topbar {
    display: none;
  }

  @media (max-width: 48rem) {
    .layout {
      grid-template-columns: minmax(0, 1fr);
    }

    .topbar {
      display: flex;
      align-items: center;
      gap: 0.5rem;
      padding: 0.5rem 0.75rem;
      background: var(--surface);
      border-bottom: 1px solid var(--border);
    }
  }
</style>
