import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { Switch } from "@/components/ui/switch";

type Filter = { enabled: boolean; games: string[] };

export function Games() {
  const [filter, setFilter] = useState<Filter>();
  const [running, setRunning] = useState<string[]>([]);
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  function refresh() {
    invoke<string[]>("running_games")
      .then(setRunning)
      .catch(() => setError("Enter an executable manually."));
  }

  useEffect(() => {
    invoke<Filter>("game_filter")
      .then(setFilter)
      .catch(() => setError("Could not load game settings."));
    refresh();
  }, []);

  async function save(next: Filter) {
    setBusy(true);
    setError("");
    try {
      await invoke("save_game_filter", { filter: next });
      setFilter(next);
      setName("");
    } catch {
      setError("Changes could not be saved. Try again.");
    } finally {
      setBusy(false);
    }
  }

  if (!filter) return <p>{error || "Loading..."}</p>;

  return (
    <fieldset disabled={busy} className="space-y-2 text-sm overflow-y-auto max-h-[240px]">
      <div className="flex items-center justify-between gap-2">
        <label htmlFor="foreground-games" className="text-sm font-medium">
          Only show the overlay when a listed game is in the foreground
        </label>
        <Switch
          id="foreground-games"
          checked={filter.enabled}
          onCheckedChange={enabled => void save({ ...filter, enabled })}
        />
      </div>
      <p>
        With the filter on, Show Overlayed in the system tray opens Settings. Turn the filter off to position the
        overlay, then turn it back on. The show/hide hotkey still works independently.
      </p>
      <div className="flex gap-2">
        <select
          aria-label="Running apps"
          className="bg-zinc-800 flex-1 min-w-0"
          value=""
          onChange={e => setName(e.target.value)}
        >
          <option value="">Choose a running app</option>
          {running.map(game => (
            <option key={game}>{game}</option>
          ))}
        </select>
        <button onClick={refresh}>Refresh</button>
      </div>
      <form
        className="flex gap-2"
        onSubmit={e => {
          e.preventDefault();
          const game = name.trim();
          const hasControlCharacter = [...game].some(character => character.charCodeAt(0) < 32);
          if (hasControlCharacter || !/^[^\\/:*?"<>|]+\.exe$/i.test(game)) {
            return setError("Enter a filename ending in .exe.");
          }
          if (filter.games.some(g => g.toLowerCase() === game.toLowerCase())) return setError("Already listed.");
          void save({ ...filter, games: [...filter.games, game] });
        }}
      >
        <input
          className="flex-1 bg-zinc-800 px-2 py-1"
          aria-label="Executable"
          value={name}
          placeholder="game.exe"
          onChange={e => setName(e.target.value)}
        />
        <button type="submit" className="text-blue-400">
          Add
        </button>
      </form>
      {error && (
        <p role="alert" className="text-red-400">
          {error}
        </p>
      )}
      {!filter.games.length && <p>With the filter on, an empty list hides the overlay everywhere.</p>}
      {filter.games.map(game => (
        <div key={game} className="flex justify-between gap-2">
          <span className="truncate" title={game}>
            {game}
          </span>
          <button
            className="text-blue-400"
            aria-label={"Remove " + game}
            onClick={() => save({ ...filter, games: filter.games.filter(g => g !== game) })}
          >
            Remove
          </button>
        </div>
      ))}
    </fieldset>
  );
}
