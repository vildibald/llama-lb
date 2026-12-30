<script lang="ts">
  import { api, SIGNED_OUT } from "../lib/api.ts";
  import type { Page } from "../lib/pages.ts";
  import type { User } from "../lib/types.ts";
  import Icon from "./Icon.svelte";

  interface Props {
    pages: Page[];
    current: string;
    user: User;
    /** Whether it lies over the page on a small screen. */
    open: boolean;
  }

  let { pages, current, user, open = $bindable() }: Props = $props();

  async function logout() {
    await api("logout", { method: "POST" });
    window.dispatchEvent(new Event(SIGNED_OUT));
  }
</script>

<svelte:window
  onkeydown={(event) => {
    if (event.key === "Escape") open = false;
  }}
/>

{#if open}
  <button
    type="button"
    class="shade"
    aria-label="Close the menu"
    onclick={() => (open = false)}
  ></button>
{/if}

<div class={["side", { open }]}>
  <div class="top">
    <a class="brand" href="#{pages[0]!.id}" onclick={() => (open = false)}>
      llama-lb
    </a>
    <button
      type="button"
      class="icon close"
      aria-label="Close"
      onclick={() => (open = false)}
    >
      <Icon name="close" />
    </button>
  </div>
  <nav aria-label="Pages">
    {#each pages as { id, title, icon } (id)}
      <a
        href="#{id}"
        aria-current={id === current ? "page" : undefined}
        onclick={() => (open = false)}
      >
        <Icon name={icon} />{title}
      </a>
    {/each}
  </nav>
  <a class="docs" href="../docs/"><Icon name="docs" />API docs</a>
  <div class="bottom">
    <span class="user">{user.username}</span>
    <button
      type="button"
      class="icon"
      aria-label="Log out"
      title="Log out"
      onclick={logout}
    >
      <Icon name="logout" />
    </button>
  </div>
</div>

<style>
  .side {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    min-height: 0;
    padding: 0.75rem;
    background: var(--surface);
    border-right: 1px solid var(--border);
  }

  .top,
  .bottom {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }

  .brand {
    flex: 1;
    padding: 0.25rem 0.75rem;
  }

  nav {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: 2px;
    min-height: 0;
    overflow-y: auto;
  }

  nav a,
  .docs {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    padding: 0.35rem 0.75rem;
    border-radius: 6px;
    color: var(--ink-2);
    text-decoration: none;
  }

  nav a:hover,
  .docs:hover {
    color: var(--ink);
  }

  nav a[aria-current] {
    background: var(--track);
    color: var(--ink);
  }

  .bottom {
    padding-top: 0.5rem;
    border-top: 1px solid var(--grid);
  }

  .user {
    flex: 1;
    overflow: hidden;
    padding-left: 0.75rem;
    text-overflow: ellipsis;
  }

  .close,
  .shade {
    display: none;
  }

  @media (max-width: 48rem) {
    .side {
      position: fixed;
      inset: 0 auto 0 0;
      z-index: 3;
      width: min(18rem, 85vw);
      transform: translateX(-100%);
      visibility: hidden;
      transition:
        transform 0.2s,
        visibility 0.2s;
    }

    .side.open {
      transform: none;
      visibility: visible;
    }

    .close {
      display: block;
    }

    .shade {
      position: fixed;
      inset: 0;
      z-index: 2;
      display: block;
      border: 0;
      border-radius: 0;
      background: rgb(0 0 0 / 40%);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .side {
      transition: none;
    }
  }
</style>
