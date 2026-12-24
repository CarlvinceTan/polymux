<script lang="ts">
  import logo from '../../assets/app-icon.webp';
  import AppIcon, {type AppId} from '../../components/AppIcon.svelte';
  import googledocs from 'simple-icons/icons/googledocs.svg?url';
  import github from 'simple-icons/icons/github.svg?url';
  import linear from 'simple-icons/icons/linear.svg?url';
  import xcode from 'simple-icons/icons/xcode.svg?url';
  import obsidian from 'simple-icons/icons/obsidian.svg?url';
  import spotify from 'simple-icons/icons/spotify.svg?url';

  type Item = {name: string; app?: AppId; glyph?: string; color?: string};
  type Group = {name: string; detail: string; items: Item[]};

  const tools: Group[] = [
    {name: 'Browser', detail: 'Any website', items: [
      {name: 'Chrome', app: 'chrome'}, {name: 'Notion', app: 'notion'}, {name: 'Figma', app: 'figma'},
      {name: 'Google Docs', glyph: googledocs, color: '#4285f4'}, {name: 'GitHub', glyph: github, color: '#f4f2ff'}, {name: 'Linear', glyph: linear, color: '#8f98ff'},
    ]},
    {name: 'Mac apps', detail: 'Apps you choose', items: [
      {name: 'Mail', app: 'mail'}, {name: 'Calendar', app: 'calendar'}, {name: 'Slack', app: 'slack'},
      {name: 'Xcode', glyph: xcode, color: '#3d9bff'}, {name: 'Obsidian', glyph: obsidian, color: '#a88bfa'}, {name: 'Spotify', glyph: spotify, color: '#1ed760'},
    ]},
  ];
</script>

{#snippet card(group: Group)}
  <article class="connection-group">
    <header><h3>{group.name}</h3><span>{group.detail}</span></header>
    <ul>
      {#each group.items as item (item.name)}
        <li>
          {#if item.app}<AppIcon id={item.app} size={26} />
          {:else}<span class="glyph" aria-hidden="true" style:--glyph={`url("${item.glyph}")`} style:--glyph-color={item.color}></span>{/if}
          <span>{item.name}</span>
        </li>
      {/each}
    </ul>
  </article>
{/snippet}

<div class="connection-map">
  <div class="connection-tier tools">
    {#each tools as group (group.name)}{@render card(group)}{/each}
  </div>
  <div class="connection-core"><img src={logo} alt="" width="26" height="26" />Polymux</div>
</div>

<style>
  .connection-map { --wire: color-mix(in srgb, var(--focus) 70%, transparent); --gap: 30px; --col: 14px; position: relative; isolation: isolate; }
  .connection-tier { position: relative; display: grid; gap: var(--col); }
  .tools { grid-template-columns: repeat(2, minmax(0, 1fr)); padding-bottom: var(--gap); }

  /* Wires: each card meets a bar, and the bar meets Polymux. */
  .tools::after { content: ''; position: absolute; inset: auto calc((100% - var(--col)) / 4) 0; border-top: 1px solid var(--wire); }
  .tools article::after, .connection-core::before { content: ''; position: absolute; left: 50%; height: var(--gap); border-left: 1px solid var(--wire); }
  .tools article::after { top: 100%; }
  .connection-core::before { bottom: 100%; }

  .connection-group { position: relative; z-index: 1; min-width: 0; padding: 18px; border: 1px solid var(--line); border-radius: var(--radius); background: var(--surface); }
  .connection-group header { display: flex; align-items: baseline; justify-content: space-between; gap: 12px; margin-bottom: 16px; }
  .connection-group h3 { margin: 0; color: var(--muted); font-size: 11px; font-weight: 600; letter-spacing: .04em; text-transform: uppercase; }
  .connection-group header span { flex: none; color: color-mix(in srgb, var(--muted) 75%, transparent); font-size: 10px; font-weight: 600; }
  .connection-group ul { display: grid; grid-template-columns: repeat(var(--cols, 6), minmax(0, 1fr)); gap: 8px; margin: 0; padding: 0; list-style: none; }
  .connection-group li { display: flex; min-width: 0; flex-direction: column; align-items: center; gap: 7px; padding: 11px 6px 9px; border-radius: var(--radius-small); background: var(--glass); box-shadow: var(--glass-edge); }
  .connection-group li > span:last-child { max-width: 100%; overflow: hidden; color: var(--muted); font-size: 10px; text-overflow: ellipsis; white-space: nowrap; }
  .glyph { width: 26px; height: 26px; background: var(--glyph-color); mask: var(--glyph) center / 22px no-repeat; }

  .connection-core { position: relative; z-index: 1; display: flex; align-items: center; gap: 8px; width: max-content; margin: var(--gap) auto 0; padding: 10px 14px 10px 11px; border: 1px solid var(--focus); border-radius: var(--radius-small); background: var(--surface); box-shadow: 0 0 44px -12px #8f7bffaa; color: var(--ink); font-size: 15px; font-weight: 700; letter-spacing: -.02em; }
  .connection-core img { border-radius: 22%; }

  @media (max-width: 760px) {
    .connection-map { --gap: 24px; }
    .tools { grid-template-columns: minmax(0, 1fr); padding: 0; }
    .tools article::after { display: none; }
    .tools::after { inset: 0 auto 0 50%; border-top: 0; border-left: 1px solid var(--wire); }
    .connection-group ul { --cols: 4; }
  }
  @media (max-width: 440px) {
    .connection-group { padding: 14px; }
    .connection-group ul { --cols: 3; }
  }
</style>
