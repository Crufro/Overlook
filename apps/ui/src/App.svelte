<script lang="ts">
  import { onMount } from 'svelte';
  import {
    LayoutGrid,
    Clock,
    Settings,
    Plus,
    Camera,
    SlidersHorizontal,
    Shield,
    WifiOff,
    X,
    Trash2,
    Lock,
    Unlock,
    Volume2,
    VolumeX,
    Sun,
    Maximize2,
    Minimize2
  } from 'lucide-svelte';
  import {
    api,
    API_BASE,
    type AuthStatus,
    type CameraConfig,
    type CameraTelemetry,
    type OverlookConfig,
    type RecordingSegment
  } from './lib/api';

  type Tab = 'live' | 'events' | 'settings';

  let activeTab = $state<Tab>('live');
  let config = $state<OverlookConfig | null>(null);
  let auth = $state<AuthStatus | null>(null);
  let locked = $state(false);
  let pinInput = $state('');
  let pinError = $state<string | null>(null);
  let verifiedPin = $state<string | undefined>(undefined);

  let telemetry = $state<Record<string, CameraTelemetry>>({});
  let segments = $state<RecordingSegment[]>([]);
  let selectedSegIds = $state<Set<string>>(new Set());
  let editingCam = $state<CameraConfig | null>(null);
  let enlargedCamId = $state<string | null>(null);
  let showPtzHud = $state(false);
  let lightStates = $state<Record<string, boolean>>({});
  let statusBanner = $state<string | null>(null);
  let serverOnline = $state(false);

  const cameras = $derived(config?.cameras ?? []);
  const enlargedCam = $derived(cameras.find((c) => c.id === enlargedCamId) ?? null);

  function showToast(msg: string) {
    statusBanner = msg;
    setTimeout(() => (statusBanner = null), 3500);
  }

  async function refreshAll() {
    try {
      const [authSt, cfg, tel, segs] = await Promise.all([
        api.authStatus(),
        api.getConfig(),
        api.getTelemetry(),
        api.getSegments()
      ]);
      auth = authSt;
      if (authSt.has_pin && authSt.require_pin_on_boot && !verifiedPin) {
        locked = true;
      }
      config = cfg;
      telemetry = Object.fromEntries(tel.map((t) => [t.camera_id, t]));
      segments = segs;
      serverOnline = true;
    } catch {
      serverOnline = false;
    }
  }

  onMount(() => {
    refreshAll();
    const timer = setInterval(async () => {
      if (locked) return;
      try {
        const tel = await api.getTelemetry();
        telemetry = Object.fromEntries(tel.map((t) => [t.camera_id, t]));
        serverOnline = true;
      } catch {
        serverOnline = false;
      }
    }, 1500);
    return () => clearInterval(timer);
  });

  async function submitUnlock() {
    pinError = null;
    const res = await api.verifyPin(pinInput);
    if (res.ok) {
      verifiedPin = pinInput;
      pinInput = '';
      locked = false;
    } else {
      pinError = 'Incorrect PIN';
      pinInput = '';
    }
  }

  function openNewCamera() {
    editingCam = {
      id: `cam_${Date.now().toString(36)}`,
      name: '',
      enabled: true,
      main_rtsp_url: '',
      sub_rtsp_url: '',
      username: 'admin',
      password: '',
      recording_mode: 'continuous_plus_alerts',
      direct_to_disk: true,
      audio_enabled: true,
      capabilities: { ptz: false, zoom: false, light: false, presets: [] },
      zones: [],
      groups: []
    };
  }

  async function saveCamera() {
    if (!editingCam) return;
    let url = editingCam.main_rtsp_url.trim();
    if (url && !url.startsWith('rtsp://') && !url.startsWith('test://')) {
      url = `rtsp://${url.replace(/^https?:\/\//, '')}`;
    }
    const payload: CameraConfig = {
      ...editingCam,
      main_rtsp_url: url,
      name: editingCam.name.trim() || editingCam.id,
      sub_rtsp_url: editingCam.sub_rtsp_url?.trim() || null,
      username: editingCam.username?.trim() || null,
      password: editingCam.password?.trim() || null
    };
    await api.upsertCamera(payload);
    editingCam = null;
    showToast('Camera saved');
    await refreshAll();
  }

  async function toggleAudio(cam: CameraConfig) {
    await api.upsertCamera({ ...cam, audio_enabled: !cam.audio_enabled });
    await refreshAll();
  }

  async function removeCamera(id: string) {
    await api.deleteCamera(id);
    if (editingCam?.id === id) editingCam = null;
    if (enlargedCamId === id) enlargedCamId = null;
    await refreshAll();
  }

  async function toggleLockClip(seg: RecordingSegment) {
    try {
      await api.lockSegments([seg.id], !seg.locked, verifiedPin);
      await refreshAll();
    } catch (e) {
      showToast((e as Error).message);
    }
  }

  async function deleteSelectedClips() {
    const ids = Array.from(selectedSegIds);
    if (!ids.length) return;
    try {
      const res = await api.deleteSegments(ids, verifiedPin);
      selectedSegIds = new Set();
      showToast(`Deleted ${res.deleted}, skipped ${res.skipped_locked} locked`);
      await refreshAll();
    } catch (e) {
      showToast((e as Error).message);
    }
  }

  function hasHwControls(cam: CameraConfig): boolean {
    const c = cam.capabilities;
    return Boolean(c && (c.ptz || c.zoom || c.light));
  }

  function sendPtz(camId: string, action: string, extra: Record<string, unknown> = {}) {
    api.sendPtz(camId, { action, ...extra }).catch(() => {});
  }

  function formatBytes(bytes: number): string {
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
</script>

{#if locked}
  <div class="flex h-full w-full items-center justify-center bg-zinc-950 p-4">
    <form
      onsubmit={(e) => {
        e.preventDefault();
        submitUnlock();
      }}
      class="flex w-80 flex-col gap-3 rounded-xl bg-zinc-900 p-6 ring-1 ring-zinc-800"
    >
      <div class="flex items-center gap-2.5">
        <div class="flex h-9 w-9 items-center justify-center rounded-lg bg-emerald-500/15 text-emerald-400">
          <Shield class="h-5 w-5" />
        </div>
        <span class="text-base font-semibold text-white">Unlock Overlook</span>
      </div>
      <input
        type="password"
        bind:value={pinInput}
        placeholder="Enter PIN / password"
        class="rounded-lg bg-zinc-950 px-3 py-2 text-sm text-white ring-1 ring-zinc-700 focus:outline-none focus:ring-emerald-500"
      />
      {#if pinError}
        <div class="text-xs text-rose-400">{pinError}</div>
      {/if}
      <button
        type="submit"
        class="rounded-lg bg-emerald-500 py-2 text-sm font-semibold text-zinc-950 hover:bg-emerald-400"
      >
        Unlock
      </button>
    </form>
  </div>
{:else}
  <div class="flex h-full w-full flex-col bg-zinc-950 text-zinc-100">
    <!-- Deliberate Top Header -->
    <header class="flex h-13 items-center justify-between border-b border-zinc-800 bg-zinc-950 px-4">
      <div class="flex items-center gap-4">
        <div class="flex items-center gap-2">
          <span class="flex h-7 w-7 items-center justify-center rounded-full bg-emerald-500/20 text-emerald-400 ring-1 ring-emerald-500/50">
            <Shield class="h-4 w-4" />
          </span>
          <span class="text-sm font-semibold text-white">Overlook</span>
        </div>

        <nav class="flex gap-1">
          {#each [['live', 'Live'], ['events', 'Events'], ['settings', 'Settings']] as [tab, label]}
            <button
              onclick={() => {
                activeTab = tab as Tab;
                if (tab !== 'live') enlargedCamId = null;
                refreshAll();
              }}
              class="rounded-md px-3 py-1.5 text-xs font-medium transition {activeTab === tab
                ? 'bg-zinc-800 text-white'
                : 'text-zinc-400 hover:text-zinc-200'}"
            >
              {label}
            </button>
          {/each}
        </nav>

        {#if statusBanner}
          <span class="rounded-md bg-emerald-500/15 px-2.5 py-1 text-xs text-emerald-300">
            {statusBanner}
          </span>
        {/if}
      </div>

      <div class="flex items-center gap-2">
        {#if auth?.has_pin}
          <button
            onclick={() => {
              locked = true;
              verifiedPin = undefined;
            }}
            class="flex items-center gap-1 rounded-md bg-zinc-900 px-2.5 py-1.5 text-xs text-zinc-300 ring-1 ring-zinc-800 hover:bg-zinc-800"
          >
            <Lock class="h-3.5 w-3.5" />
            Lock
          </button>
        {/if}
        {#if activeTab === 'live'}
          <button
            onclick={openNewCamera}
            class="flex items-center gap-1 rounded-md bg-emerald-500 px-3 py-1.5 text-xs font-semibold text-zinc-950 hover:bg-emerald-400"
          >
            <Plus class="h-3.5 w-3.5" />
            Camera
          </button>
        {/if}
        <span
          title={serverOnline ? 'Connected' : 'Disconnected'}
          class="ml-1 h-2.5 w-2.5 rounded-full {serverOnline ? 'bg-emerald-400' : 'bg-rose-500'}"
        ></span>
      </div>
    </header>

    <div class="flex flex-1 overflow-hidden">
      <main class="flex-1 overflow-auto p-4">
        {#if activeTab === 'live'}
          {#if cameras.length === 0}
            <div class="flex h-full flex-col items-center justify-center gap-3">
              <Camera class="h-10 w-10 text-zinc-600" />
              <div class="text-sm font-medium text-zinc-300">No cameras configured</div>
              <button
                onclick={openNewCamera}
                class="rounded-lg bg-emerald-500 px-4 py-2 text-xs font-semibold text-zinc-950 hover:bg-emerald-400"
              >
                + Add Camera
              </button>
            </div>
          {:else if enlargedCam}
            {@const tel = telemetry[enlargedCam.id]}
            <div class="flex h-full flex-col gap-3">
              <div class="flex items-center justify-between rounded-lg bg-zinc-900 px-3 py-2 ring-1 ring-zinc-800">
                <div class="flex items-center gap-3">
                  <button
                    onclick={() => {
                      enlargedCamId = null;
                      showPtzHud = false;
                    }}
                    class="flex items-center gap-1 rounded-md bg-zinc-800 px-2.5 py-1 text-xs text-zinc-200 hover:bg-zinc-700"
                  >
                    <Minimize2 class="h-3.5 w-3.5" />
                    All Cameras
                  </button>
                  <span class="text-sm font-semibold text-white">{enlargedCam.name}</span>
                </div>

                <div class="flex items-center gap-2">
                  <button
                    onclick={() => toggleAudio(enlargedCam)}
                    class="flex items-center gap-1 rounded-md px-2.5 py-1 text-xs ring-1 {enlargedCam.audio_enabled
                      ? 'bg-emerald-500/15 text-emerald-300 ring-emerald-500/40'
                      : 'bg-zinc-800 text-zinc-400 ring-zinc-700'}"
                  >
                    {#if enlargedCam.audio_enabled}
                      <Volume2 class="h-3.5 w-3.5" /> Audio ON
                    {:else}
                      <VolumeX class="h-3.5 w-3.5" /> Audio OFF
                    {/if}
                  </button>

                  {#if hasHwControls(enlargedCam)}
                    <button
                      onclick={() => (showPtzHud = !showPtzHud)}
                      class="rounded-md px-2.5 py-1 text-xs font-semibold {showPtzHud
                        ? 'bg-emerald-500 text-zinc-950'
                        : 'bg-zinc-800 text-zinc-200 ring-1 ring-zinc-700'}"
                    >
                      Controls
                    </button>
                  {/if}

                  <button
                    onclick={() => (editingCam = { ...enlargedCam })}
                    class="rounded-md bg-zinc-800 px-2.5 py-1 text-xs text-zinc-200 hover:bg-zinc-700"
                  >
                    Settings
                  </button>
                </div>
              </div>

              <div class="relative flex flex-1 items-center justify-center overflow-hidden rounded-xl bg-black ring-1 ring-zinc-800">
                {#if tel?.status === 'online'}
                  <video
                    src={`${API_BASE}/cameras/${encodeURIComponent(enlargedCam.id)}/live.mp4`}
                    autoplay
                    muted
                    playsinline
                    class="h-full w-full object-contain"
                  ></video>
                {:else}
                  <div class="text-xs text-zinc-500">{tel?.last_error ?? tel?.status ?? 'Connecting...'}</div>
                {/if}

                {#if showPtzHud && hasHwControls(enlargedCam)}
                  <div class="absolute right-4 bottom-4 flex w-48 flex-col gap-2 rounded-xl bg-zinc-950/90 p-3 ring-1 ring-zinc-700 backdrop-blur">
                    <div class="flex items-center justify-between">
                      <span class="text-[10px] font-semibold tracking-wider text-zinc-400">CONTROLS</span>
                      <button onclick={() => (showPtzHud = false)} class="text-zinc-400 hover:text-white">
                        <X class="h-3.5 w-3.5" />
                      </button>
                    </div>
                    {#if enlargedCam.capabilities?.ptz}
                      <div class="grid grid-cols-3 gap-1">
                        <div></div>
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { tilt: 0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="rounded bg-zinc-800 py-1.5 text-xs hover:bg-zinc-700"
                        >Up</button>
                        <div></div>
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { pan: -0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="rounded bg-zinc-800 py-1.5 text-xs hover:bg-zinc-700"
                        >Left</button>
                        <button
                          onclick={() => sendPtz(enlargedCam.id, 'stop')}
                          class="rounded bg-zinc-900 py-1.5 text-[11px] text-zinc-400 hover:bg-zinc-800"
                        >Stop</button>
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { pan: 0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="rounded bg-zinc-800 py-1.5 text-xs hover:bg-zinc-700"
                        >Right</button>
                        <div></div>
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { tilt: -0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="rounded bg-zinc-800 py-1.5 text-xs hover:bg-zinc-700"
                        >Down</button>
                        <div></div>
                      </div>
                    {/if}
                    {#if enlargedCam.capabilities?.zoom}
                      <div class="flex items-center justify-between gap-2">
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { zoom: -0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="flex-1 rounded bg-zinc-800 py-1 text-xs hover:bg-zinc-700"
                        >-</button>
                        <span class="text-[11px] text-zinc-400">Zoom</span>
                        <button
                          onpointerdown={() => sendPtz(enlargedCam.id, 'move', { zoom: 0.5 })}
                          onpointerup={() => sendPtz(enlargedCam.id, 'stop')}
                          class="flex-1 rounded bg-zinc-800 py-1 text-xs hover:bg-zinc-700"
                        >+</button>
                      </div>
                    {/if}
                    {#if enlargedCam.capabilities?.light}
                      {@const on = Boolean(lightStates[enlargedCam.id])}
                      <button
                        onclick={() => {
                          lightStates[enlargedCam.id] = !on;
                          sendPtz(enlargedCam.id, 'light', { on: !on });
                        }}
                        class="flex items-center justify-center gap-1.5 rounded py-1.5 text-xs font-semibold {on
                          ? 'bg-amber-500 text-zinc-950'
                          : 'bg-zinc-800 text-zinc-200 hover:bg-zinc-700'}"
                      >
                        <Sun class="h-3.5 w-3.5" />
                        {on ? 'Light: ON' : 'Light: OFF'}
                      </button>
                    {/if}
                  </div>
                {/if}
              </div>
            </div>
          {:else}
            <!-- Adaptive Masonry Grid (never squashes video) -->
            <div
              class="grid h-full gap-3 {cameras.length === 1
                ? 'grid-cols-1'
                : cameras.length === 3
                  ? 'grid-cols-1 lg:grid-cols-3 lg:grid-rows-2'
                  : cameras.length <= 4
                    ? 'grid-cols-1 md:grid-cols-2'
                    : 'grid-cols-1 md:grid-cols-3'}"
            >
              {#each cameras as cam, idx (cam.id)}
                {@const tel = telemetry[cam.id]}
                <div
                  ondblclick={() => (enlargedCamId = cam.id)}
                  role="region"
                  class="group relative overflow-hidden rounded-xl bg-black ring-1 ring-zinc-800 {cameras.length === 3 && idx === 0
                    ? 'lg:col-span-2 lg:row-span-2'
                    : ''}"
                >
                  <div class="flex h-full w-full items-center justify-center">
                    {#if tel?.status === 'online'}
                      <video
                        src={`${API_BASE}/cameras/${encodeURIComponent(cam.id)}/live.mp4`}
                        autoplay
                        muted
                        playsinline
                        class="h-full w-full object-contain"
                      ></video>
                    {:else}
                      <div class="flex flex-col items-center gap-1 text-zinc-500">
                        <WifiOff class="h-5 w-5" />
                        <span class="text-xs">{tel?.last_error ?? tel?.status ?? 'Connecting...'}</span>
                      </div>
                    {/if}
                  </div>

                  <div class="absolute inset-x-0 top-0 flex items-center justify-between bg-gradient-to-b from-black/80 to-transparent px-3 py-2">
                    <div class="flex items-center gap-2">
                      <span class="h-2 w-2 rounded-full {tel?.status === 'online' ? 'bg-emerald-400' : 'bg-amber-400'}"></span>
                      <span class="text-xs font-semibold text-white">{cam.name}</span>
                    </div>
                    <div class="flex items-center gap-1.5">
                      {#if tel?.status === 'online'}
                        <span class="font-mono text-[11px] text-zinc-300">
                          {tel.fps.toFixed(0)} fps · {tel.bitrate_kbps} kbps
                        </span>
                      {/if}
                      <button
                        onclick={() => (enlargedCamId = cam.id)}
                        title="Enlarge"
                        class="rounded bg-black/60 p-1 text-zinc-300 opacity-0 transition hover:text-white group-hover:opacity-100"
                      >
                        <Maximize2 class="h-3.5 w-3.5" />
                      </button>
                      <button
                        onclick={() => (editingCam = { ...cam })}
                        title="Settings"
                        class="rounded bg-black/60 p-1 text-zinc-300 opacity-0 transition hover:text-white group-hover:opacity-100"
                      >
                        <SlidersHorizontal class="h-3.5 w-3.5" />
                      </button>
                    </div>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        {:else if activeTab === 'events'}
          <div class="flex flex-col gap-3">
            <div class="flex items-center justify-between">
              <span class="text-sm font-semibold text-white">Recorded Clips ({segments.length})</span>
              <div class="flex gap-2">
                {#if selectedSegIds.size > 0}
                  <button
                    onclick={deleteSelectedClips}
                    class="rounded-md bg-rose-500/20 px-3 py-1 text-xs font-medium text-rose-300 hover:bg-rose-500/30"
                  >
                    Delete Selected ({selectedSegIds.size})
                  </button>
                {/if}
              </div>
            </div>

            <div class="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3">
              {#each segments as seg (seg.id)}
                <div class="flex items-center justify-between rounded-lg bg-zinc-900 p-3 ring-1 ring-zinc-800">
                  <div class="flex items-center gap-2.5">
                    <input
                      type="checkbox"
                      checked={selectedSegIds.has(seg.id)}
                      onchange={(e) => {
                        const next = new Set(selectedSegIds);
                        if ((e.target as HTMLInputElement).checked) next.add(seg.id);
                        else next.delete(seg.id);
                        selectedSegIds = next;
                      }}
                      class="accent-emerald-500"
                    />
                    <div>
                      <div class="flex items-center gap-2 text-xs font-semibold text-white">
                        {seg.camera_id}
                        {#if seg.locked}
                          <span class="rounded bg-amber-500/20 px-1.5 py-0.5 text-[10px] text-amber-400">LOCKED</span>
                        {/if}
                      </div>
                      <div class="font-mono text-[11px] text-zinc-400">
                        {new Date(seg.start_time).toLocaleString()} · {formatBytes(seg.size_bytes)}
                      </div>
                    </div>
                  </div>

                  <button
                    onclick={() => toggleLockClip(seg)}
                    title={seg.locked ? 'Unlock' : 'Lock'}
                    class="rounded-md bg-zinc-800 p-1.5 text-zinc-300 hover:bg-zinc-700"
                  >
                    {#if seg.locked}
                      <Unlock class="h-3.5 w-3.5 text-amber-400" />
                    {:else}
                      <Lock class="h-3.5 w-3.5" />
                    {/if}
                  </button>
                </div>
              {:else}
                <div class="col-span-full py-12 text-center text-xs text-zinc-500">
                  No recorded clips yet
                </div>
              {/each}
            </div>
          </div>
        {:else if activeTab === 'settings' && config}
          <div class="mx-auto flex max-w-xl flex-col gap-4">
            <div class="rounded-xl bg-zinc-900 p-4 ring-1 ring-zinc-800">
              <div class="mb-3 text-sm font-semibold text-white">Storage Quotas</div>
              <div class="grid grid-cols-3 gap-3">
                <label class="flex flex-col gap-1 text-xs text-zinc-400">
                  Max Hot (GB)
                  <input
                    type="number"
                    bind:value={config.storage.max_hot_gb}
                    onblur={() => config && api.saveConfig(config)}
                    class="rounded-lg bg-zinc-950 px-3 py-1.5 text-white ring-1 ring-zinc-700"
                  />
                </label>
                <label class="flex flex-col gap-1 text-xs text-zinc-400">
                  Auto-Split (s)
                  <input
                    type="number"
                    bind:value={config.storage.segment_seconds}
                    onblur={() => config && api.saveConfig(config)}
                    class="rounded-lg bg-zinc-950 px-3 py-1.5 text-white ring-1 ring-zinc-700"
                  />
                </label>
                <label class="flex flex-col gap-1 text-xs text-zinc-400">
                  Pre-Trigger (s)
                  <input
                    type="number"
                    bind:value={config.storage.pre_trigger_seconds}
                    onblur={() => config && api.saveConfig(config)}
                    class="rounded-lg bg-zinc-950 px-3 py-1.5 text-white ring-1 ring-zinc-700"
                  />
                </label>
              </div>
            </div>
          </div>
        {/if}
      </main>

      {#if editingCam}
        <aside class="flex w-80 flex-col border-l border-zinc-800 bg-zinc-950 p-4">
          <div class="flex items-center justify-between pb-3">
            <span class="text-sm font-semibold text-white">Camera Settings</span>
            <button onclick={() => (editingCam = null)} class="rounded p-1 text-zinc-400 hover:bg-zinc-800 hover:text-white">
              <X class="h-4 w-4" />
            </button>
          </div>

          <div class="flex flex-1 flex-col gap-3 overflow-auto">
            <label class="flex flex-col gap-1 text-xs text-zinc-400">
              Name
              <input bind:value={editingCam.name} class="rounded-lg bg-zinc-900 px-3 py-2 text-white ring-1 ring-zinc-700" />
            </label>
            <label class="flex flex-col gap-1 text-xs text-zinc-400">
              Address / RTSP URL
              <input bind:value={editingCam.main_rtsp_url} class="rounded-lg bg-zinc-900 px-3 py-2 font-mono text-xs text-white ring-1 ring-zinc-700" />
            </label>
            <div class="grid grid-cols-2 gap-2">
              <label class="flex flex-col gap-1 text-xs text-zinc-400">
                Username
                <input bind:value={editingCam.username} class="rounded-lg bg-zinc-900 px-3 py-2 text-white ring-1 ring-zinc-700" />
              </label>
              <label class="flex flex-col gap-1 text-xs text-zinc-400">
                Password
                <input type="password" bind:value={editingCam.password} class="rounded-lg bg-zinc-900 px-3 py-2 text-white ring-1 ring-zinc-700" />
              </label>
            </div>
            <label class="flex items-center justify-between text-xs text-zinc-300">
              Record Audio
              <input type="checkbox" bind:checked={editingCam.audio_enabled} class="accent-emerald-500" />
            </label>
            {#if editingCam.capabilities}
              <label class="flex items-center justify-between text-xs text-zinc-300">
                Pan / Tilt (PTZ)
                <input type="checkbox" bind:checked={editingCam.capabilities.ptz} class="accent-emerald-500" />
              </label>
              <label class="flex items-center justify-between text-xs text-zinc-300">
                Zoom
                <input type="checkbox" bind:checked={editingCam.capabilities.zoom} class="accent-emerald-500" />
              </label>
              <label class="flex items-center justify-between text-xs text-zinc-300">
                Spotlight / Light
                <input type="checkbox" bind:checked={editingCam.capabilities.light} class="accent-emerald-500" />
              </label>
            {/if}
          </div>

          <div class="mt-4 flex items-center justify-between border-t border-zinc-800 pt-3">
            <button
              onclick={() => editingCam && removeCamera(editingCam.id)}
              class="flex items-center gap-1 rounded-md px-2.5 py-1.5 text-xs text-rose-400 hover:bg-rose-500/10"
            >
              <Trash2 class="h-3.5 w-3.5" />
              Delete
            </button>
            <button
              onclick={saveCamera}
              class="rounded-md bg-emerald-500 px-4 py-1.5 text-xs font-semibold text-zinc-950 hover:bg-emerald-400"
            >
              Save
            </button>
          </div>
        </aside>
      {/if}
    </div>
  </div>
{/if}
