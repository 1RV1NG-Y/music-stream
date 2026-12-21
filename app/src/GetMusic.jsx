import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Check, CircleAlert, CircleCheck, ClipboardPaste, CloudDownload, Disc3, Download, ExternalLink, FileSpreadsheet,
  Loader2, RefreshCw, Search, Settings2, Trash2, X,
} from 'lucide-react';
import { errorText, music, on } from './api.mjs';
import { formatTime, isInLibrary, libraryTrackKeys } from './library.mjs';
import { readClipboard } from './platform.mjs';

const QUALITIES = [
  { id: 'lossless16', label: '16-bit FLAC' },
  { id: 'hiRes24', label: '24-bit 96k' },
  { id: 'hiResMax', label: '24-bit Max' },
];

const PROVIDERS = [
  { id: 'qobuzThenTidal', label: 'Qobuz → Tidal' },
  { id: 'tidalThenQobuz', label: 'Tidal → Qobuz' },
  { id: 'qobuzOnly', label: 'Qobuz only' },
  { id: 'tidalOnly', label: 'Tidal only' },
];

const DEFAULT_CFG = {
  quality: 'lossless16',
  providerMode: 'qobuzThenTidal',
  embedLyrics: true,
  strictQuality: false,
  qobuzCustomEndpoint: '',
  qobuzCustomApiKey: '',
  tidalCustomEndpoint: '',
};

const bytesMb = n => `${(n / 1e6).toFixed(1)} MB`;

/** Hook tracking live Get Music background jobs & browser verification prompts. */
export function useFetchState() {
  const [state, setState] = useState({ jobs: [], verify: null });
  useEffect(() => {
    music('fetchState').then(setState, () => {});
    return on('fetch-state', setState);
  }, []);
  return state;
}

/** Shared Get Music page: works identically on Desktop (Linux/Windows) and Android. */
export default function GetMusic({ tracks, mobile = false }) {
  const [query, setQuery] = useState('');
  const [busy, setBusy] = useState(false);
  const [importProgress, setImportProgress] = useState(null);
  const [result, setResult] = useState(null);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [cfg, setCfg] = useState(DEFAULT_CFG);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [savePlaylist, setSavePlaylist] = useState(true);
  const [playlistName, setPlaylistName] = useState('');
  const [unmatchedOpen, setUnmatchedOpen] = useState(false);
  const [grantInput, setGrantInput] = useState('');
  const fileRef = useRef(null);

  const fetchState = useFetchState();
  const jobs = fetchState.jobs ?? [];
  const verify = fetchState.verify;

  useEffect(() => {
    music('fetchConfig').then(c => c && setCfg({ ...DEFAULT_CFG, ...c }), () => {});
    return on('fetch-import-progress', setImportProgress);
  }, []);

  const ownedKeys = useMemo(() => libraryTrackKeys(tracks), [tracks]);
  const jobById = useMemo(() => new Map(jobs.map(j => [j.id, j])), [jobs]);

  const updateCfg = async patch => {
    const next = { ...cfg, ...patch };
    setCfg(next);
    try {
      const saved = await music('setFetchConfig', next);
      if (saved) setCfg({ ...DEFAULT_CFG, ...saved });
    } catch (e) {
      setError(errorText(e));
    }
  };

  const runSearch = async e => {
    e?.preventDefault();
    const q = query.trim();
    if (!q || busy) return;
    setBusy(true);
    setError('');
    setNotice('');
    setUnmatchedOpen(false);
    try {
      const res = await music('fetchSearch', { query: q });
      setResult(res);
      const isList = res.kind === 'playlist' || res.kind === 'import';
      setSavePlaylist(isList);
      setPlaylistName(res.name || '');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const handleFile = async e => {
    const file = e.target.files?.[0];
    e.target.value = '';
    if (!file) return;
    setBusy(true);
    setError('');
    setNotice('');
    setImportProgress({ done: 0, total: 0 });
    setUnmatchedOpen(false);
    try {
      const content = await file.text();
      const res = await music('fetchImport', { filename: file.name, content, minScore: 0.62 });
      setResult(res);
      setSavePlaylist(true);
      setPlaylistName(res.name || file.name.replace(/\.[^.]+$/, ''));
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
      setImportProgress(null);
    }
  };

  const enqueueTracks = async (list, withPlaylist) => {
    if (!list.length) return;
    setError('');
    setNotice('');
    try {
      const r = await music('fetchStart', {
        tracks: list,
        playlistName: withPlaylist && playlistName.trim() ? playlistName.trim() : null,
      });
      if (r?.queued) {
        setNotice(`Queued ${r.queued} ${r.queued === 1 ? 'song' : 'songs'}.`);
      }
    } catch (err) {
      setError(errorText(err));
    }
  };

  const submitGrant = async raw => {
    const val = (raw ?? grantInput).trim();
    if (!val) return;
    setError('');
    try {
      await music('fetchSubmitGrant', { input: val });
      setGrantInput('');
      setNotice('Verified — resuming download…');
    } catch (err) {
      setError(errorText(err));
    }
  };

  const pasteAndSubmitGrant = async () => {
    const text = (await readClipboard()).trim();
    if (!text) {
      setError('Clipboard is empty — tap "Copy link" on the verification page first, or paste it below.');
      return;
    }
    setGrantInput(text);
    await submitGrant(text);
  };

  const resultTracks = result?.tracks ?? [];
  const missingTracks = useMemo(
    () => resultTracks.filter(t => !isInLibrary(t, ownedKeys)),
    [resultTracks, ownedKeys],
  );
  const activeJobs = jobs.filter(j => !['done', 'alreadyThere', 'failed'].includes(j.state));
  const failedJobs = jobs.filter(j => j.state === 'failed');

  return (
    <section className={`get-music ${mobile ? 'get-mobile' : 'page'}`}>
      {!mobile && (
        <div className="get-head">
          <div>
            <h1 className="page-title">Get music</h1>
            <p className="page-sub">Search or paste a Spotify, Qobuz, or Tidal link — or import a .csv / .m3u playlist.</p>
          </div>
        </div>
      )}

      <form className="get-bar" onSubmit={runSearch}>
        <div className="get-input-wrap">
          <Search size={16} aria-hidden="true" />
          <input
            type="search"
            placeholder="Search songs or paste a Spotify / Qobuz / Tidal link…"
            value={query}
            onChange={e => setQuery(e.target.value)}
            disabled={busy}
          />
          {query && !busy && (
            <button type="button" className="icon-button" aria-label="Clear" onClick={() => setQuery('')}>
              <X size={16} />
            </button>
          )}
        </div>
        <button type="submit" className="primary" disabled={busy || !query.trim()}>
          {busy && !importProgress ? <Loader2 size={16} className="spin" /> : <Search size={16} />}
          <span>{query.trim().startsWith('http') || query.trim().startsWith('spotify:') ? 'Resolve' : 'Search'}</span>
        </button>
        <button type="button" disabled={busy} onClick={() => fileRef.current?.click()} title="Import a .csv or .m3u / .m3u8 playlist">
          <FileSpreadsheet size={16} />
          <span>Import playlist</span>
        </button>
        <input ref={fileRef} type="file" accept=".csv,.m3u,.m3u8,.txt,text/csv,audio/x-mpegurl" hidden onChange={handleFile} />
      </form>

      {/* Quality + Provider toggles (always one tap away) */}
      <div className="get-options">
        <div className="get-opt-group">
          <span className="get-opt-label">Quality</span>
          <div className="segmented" role="radiogroup" aria-label="Download quality">
            {QUALITIES.map(q => (
              <button key={q.id} type="button" role="radio" aria-checked={cfg.quality === q.id}
                className={cfg.quality === q.id ? 'on' : ''} onClick={() => updateCfg({ quality: q.id })}>
                {q.label}
              </button>
            ))}
          </div>
        </div>
        <div className="get-opt-group">
          <span className="get-opt-label">Providers</span>
          <div className="segmented" role="radiogroup" aria-label="Provider order">
            {PROVIDERS.map(p => (
              <button key={p.id} type="button" role="radio" aria-checked={cfg.providerMode === p.id}
                className={cfg.providerMode === p.id ? 'on' : ''} onClick={() => updateCfg({ providerMode: p.id })}>
                {p.label}
              </button>
            ))}
          </div>
        </div>
        <button type="button" className={`small ${advancedOpen ? 'get-opt-on' : ''}`} onClick={() => setAdvancedOpen(o => !o)}>
          <Settings2 size={14} /> Options
        </button>
      </div>

      {advancedOpen && (
        <div className="get-advanced">
          <label className="get-toggle">
            <input type="checkbox" checked={cfg.embedLyrics} onChange={e => updateCfg({ embedLyrics: e.target.checked })} />
            <span>Embed synced lyrics (LRCLib)</span>
          </label>
          {cfg.quality !== 'lossless16' && (
            <label className="get-toggle">
              <input type="checkbox" checked={cfg.strictQuality} onChange={e => updateCfg({ strictQuality: e.target.checked })} />
              <span>Strict 24-bit (don’t downgrade to 16-bit on Qobuz)</span>
            </label>
          )}
          <div className="get-endpoints">
            <label>
              <span>Custom Qobuz endpoint (optional, qobuz-rest-api)</span>
              <input type="text" placeholder="https://example.com" value={cfg.qobuzCustomEndpoint}
                onChange={e => setCfg(c => ({ ...c, qobuzCustomEndpoint: e.target.value }))}
                onBlur={() => updateCfg({ qobuzCustomEndpoint: cfg.qobuzCustomEndpoint })} />
            </label>
            <label>
              <span>Custom Qobuz API key (optional)</span>
              <input type="text" placeholder="X-API-Key" value={cfg.qobuzCustomApiKey}
                onChange={e => setCfg(c => ({ ...c, qobuzCustomApiKey: e.target.value }))}
                onBlur={() => updateCfg({ qobuzCustomApiKey: cfg.qobuzCustomApiKey })} />
            </label>
            <label>
              <span>Custom Tidal endpoint (optional, hifi-api)</span>
              <input type="text" placeholder="https://example.com" value={cfg.tidalCustomEndpoint}
                onChange={e => setCfg(c => ({ ...c, tidalCustomEndpoint: e.target.value }))}
                onBlur={() => updateCfg({ tidalCustomEndpoint: cfg.tidalCustomEndpoint })} />
            </label>
          </div>
          <div className="row">
            <button type="button" className="small" onClick={async () => {
              await music('fetchClearSessions');
              setNotice('Cleared saved gateway sessions.');
            }}>
              <RefreshCw size={14} /> Reset gateway sessions
            </button>
          </div>
        </div>
      )}

      {verify && (
        <div className="get-verify" role="status">
          <div className="get-verify-text">
            <strong>Browser verification needed ({verify.provider})</strong>
            <small>1. Complete the check in your browser. 2. Tap “Copy link” on the page. 3. Tap “Paste link” below.</small>
          </div>
          <div className="row">
            <button type="button" className="primary small" onClick={() => music('openUrl', { url: verify.url }).catch(e => setError(errorText(e)))}>
              <ExternalLink size={14} /> Open verification
            </button>
            <button type="button" className="small" onClick={pasteAndSubmitGrant}>
              <ClipboardPaste size={14} /> Paste link
            </button>
            <button type="button" className="small" onClick={() => music('fetchCancel')}>Cancel</button>
          </div>
          <form className="get-verify-form" onSubmit={e => { e.preventDefault(); submitGrant(); }}>
            <input type="text" placeholder="Or paste mornye://session-grant?… link here" value={grantInput}
              onChange={e => setGrantInput(e.target.value)} />
            <button type="submit" className="small" disabled={!grantInput.trim()}>Submit</button>
          </form>
        </div>
      )}

      {importProgress && (
        <div className="get-import-prog">
          <Loader2 size={16} className="spin accent" />
          <span>Matching playlist tracks… {importProgress.total ? `${importProgress.done} of ${importProgress.total}` : ''}</span>
          <button type="button" className="small" onClick={() => music('fetchCancel')}>Cancel</button>
        </div>
      )}

      {error && <p className="get-banner error" role="alert">{error} <button type="button" className="icon-button" onClick={() => setError('')}><X size={14} /></button></p>}
      {notice && <p className="get-banner ok">{notice} <button type="button" className="icon-button" onClick={() => setNotice('')}><X size={14} /></button></p>}

      {/* Results list */}
      {result && (
        <div className="get-results">
          <div className="get-results-head">
            <div className="get-results-meta">
              {result.coverUrl && <img className="get-res-cover" src={result.coverUrl} alt="" />}
              <div>
                <small className="kicker">{result.kind}</small>
                <h2>{result.name || 'Results'}</h2>
                <p className="hint">
                  {resultTracks.length} {resultTracks.length === 1 ? 'song' : 'songs'}
                  {resultTracks.length - missingTracks.length > 0 && ` · ${resultTracks.length - missingTracks.length} already in library`}
                  {result.unmatched?.length > 0 && ` · ${result.unmatched.length} unmatched`}
                </p>
              </div>
            </div>

            {resultTracks.length > 1 && (
              <div className="get-batch-bar">
                <label className="get-toggle">
                  <input type="checkbox" checked={savePlaylist} onChange={e => setSavePlaylist(e.target.checked)} />
                  <span>Also save as playlist</span>
                </label>
                {savePlaylist && (
                  <input type="text" className="get-pl-name" placeholder="Playlist name" value={playlistName}
                    onChange={e => setPlaylistName(e.target.value)} maxLength={200} />
                )}
                <div className="row">
                  <button type="button" className="primary small" disabled={!missingTracks.length}
                    onClick={() => enqueueTracks(missingTracks, savePlaylist)}>
                    <CloudDownload size={15} />
                    {missingTracks.length === resultTracks.length
                      ? `Get all (${resultTracks.length})`
                      : `Get missing (${missingTracks.length})`}
                  </button>
                  {missingTracks.length < resultTracks.length && (
                    <button type="button" className="small" onClick={() => enqueueTracks(resultTracks, savePlaylist)}>
                      Get all ({resultTracks.length})
                    </button>
                  )}
                </div>
              </div>
            )}
          </div>

          {result.unmatched?.length > 0 && (
            <div className="get-unmatched">
              <button type="button" className="link" onClick={() => setUnmatchedOpen(o => !o)}>
                {unmatchedOpen ? 'Hide' : 'Show'} {result.unmatched.length} unmatched {result.unmatched.length === 1 ? 'row' : 'rows'}
              </button>
              {unmatchedOpen && (
                <ul>
                  {result.unmatched.map(u => (
                    <li key={`${u.row}-${u.raw}`}><strong>Row {u.row}:</strong> {u.raw} <small>({u.reason})</small></li>
                  ))}
                </ul>
              )}
            </div>
          )}

          {resultTracks.length === 0 ? (
            <p className="hint">No matching songs found.</p>
          ) : (
            <div className="get-list">
              {resultTracks.map(t => {
                const owned = isInLibrary(t, ownedKeys);
                const job = jobById.get(t.id);
                const working = job && !['done', 'alreadyThere', 'failed'].includes(job.state);
                return (
                  <div key={t.id} className="get-row">
                    {t.coverUrl
                      ? <img className="get-art" src={t.coverUrl} alt="" loading="lazy" />
                      : <div className="get-art get-art-empty"><Disc3 size={18} /></div>}
                    <div className="get-row-text">
                      <strong>{t.title}</strong>
                      <small>{t.artist}{t.album ? ` · ${t.album}` : ''}</small>
                    </div>
                    {owned && <span className="get-pill owned">In library</span>}
                    {t.durationMs > 0 && <span className="get-dur">{formatTime(t.durationMs)}</span>}
                    {working ? (
                      <span className="get-row-status"><Loader2 size={15} className="spin accent" /> {job.total > 0 ? `${Math.round((job.done / job.total) * 100)}%` : ''}</span>
                    ) : job?.state === 'done' || job?.state === 'alreadyThere' ? (
                      <span className="get-row-status ok"><Check size={16} /></span>
                    ) : (
                      <button type="button" className="small" onClick={() => enqueueTracks([t], false)}
                        title={owned ? 'Download again' : 'Download to library'}>
                        <Download size={14} /> {mobile ? '' : 'Get'}
                      </button>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}

      {/* Active / recent queue */}
      {jobs.length > 0 && (
        <div className="get-queue">
          <div className="get-queue-head">
            <h3>Queue ({jobs.length})</h3>
            <div className="row">
              {failedJobs.length > 0 && (
                <button type="button" className="small" onClick={() => music('fetchRetry', {})}>
                  <RefreshCw size={14} /> Retry failed ({failedJobs.length})
                </button>
              )}
              {activeJobs.length > 0 ? (
                <button type="button" className="small" onClick={() => music('fetchCancel')}>Cancel</button>
              ) : (
                <button type="button" className="small" onClick={() => music('fetchClear')}>
                  <Trash2 size={14} /> Clear
                </button>
              )}
            </div>
          </div>
          <div className="get-list">
            {jobs.map(j => {
              const pct = j.total > 0 ? Math.min(100, Math.round((j.done / j.total) * 100)) : 0;
              return (
                <div key={j.id} className="get-job">
                  <div className="get-job-top">
                    {j.state === 'done' || j.state === 'alreadyThere'
                      ? <CircleCheck size={16} className="ok" />
                      : j.state === 'failed'
                        ? <CircleAlert size={16} className="danger" />
                        : j.state === 'queued'
                          ? <CloudDownload size={16} className="muted" />
                          : <Loader2 size={16} className="spin accent" />}
                    <div className="get-row-text">
                      <strong>{j.track.title}</strong>
                      <small>
                        {j.track.artist} · {j.stage}
                        {j.total > 0 && (j.state === 'fetching' || j.state === 'transferring') && ` (${bytesMb(j.done)} / ${bytesMb(j.total)})`}
                      </small>
                    </div>
                    {j.provider && <span className="get-pill">{j.provider}{j.quality ? ` · ${j.quality}` : ''}</span>}
                    {j.state === 'failed' && (
                      <button type="button" className="link small" onClick={() => music('fetchRetry', { ids: [j.id] })}>Retry</button>
                    )}
                  </div>
                  {(j.state === 'fetching' || j.state === 'transferring') && (
                    <div className="downloads-bar"><span style={{ width: `${j.total > 0 ? pct : 15}%` }} /></div>
                  )}
                  {j.error && <small className="downloads-failed">{j.error}</small>}
                </div>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}

/** Compact floating progress card for active Get Music jobs when browsing other pages. */
export function FetchCard({ onOpen }) {
  const { jobs = [], verify } = useFetchState();
  if (!jobs.length && !verify) return null;
  const active = jobs.filter(j => !['done', 'alreadyThere', 'failed'].includes(j.state));
  const done = jobs.filter(j => j.state === 'done').length;
  const already = jobs.filter(j => j.state === 'alreadyThere').length;
  const failed = jobs.filter(j => j.state === 'failed');
  const current = jobs.find(j => j.state === 'fetching' || j.state === 'transferring');
  const pct = current?.total > 0 ? Math.min(100, Math.round((current.done / current.total) * 100)) : 0;

  return (
    <div className="transfer">
      {verify ? (
        <>
          <div className="downloads-row">
            <ExternalLink size={16} className="accent" />
            <strong onClick={onOpen} style={{ cursor: onOpen ? 'pointer' : 'default' }}>Verify {verify.provider} in browser</strong>
            <button type="button" className="primary small" onClick={onOpen || (() => music('openUrl', { url: verify.url }))}>Verify</button>
          </div>
        </>
      ) : active.length > 0 ? (
        <>
          <div className="downloads-row">
            <CloudDownload size={16} className="accent" />
            <strong onClick={onOpen} style={{ cursor: onOpen ? 'pointer' : 'default' }}>
              Getting {done + already + 1} of {jobs.length}
            </strong>
            <button type="button" className="small" onClick={() => music('fetchCancel')}>Cancel</button>
          </div>
          <div className="downloads-bar"><span style={{ width: `${current?.total > 0 ? pct : 15}%` }} /></div>
          {current && <small className="downloads-now">{current.track.title} · {current.stage}</small>}
        </>
      ) : (
        <>
          <div className="downloads-row">
            {failed.length ? <CircleAlert size={16} className="danger" /> : <CircleCheck size={16} className="ok" />}
            <strong>
              {done ? `Added ${done} ${done === 1 ? 'song' : 'songs'}` : already ? 'Already in library' : 'Nothing was added'}
            </strong>
            <button type="button" className="icon-button" aria-label="Dismiss" onClick={() => music('fetchClear')}><X size={16} /></button>
          </div>
          {failed.length > 0 && (
            <small className="downloads-failed">
              {failed.length} failed: {failed[0].error}
              <button type="button" className="link" onClick={() => music('fetchRetry', {})}>Try again</button>
            </small>
          )}
        </>
      )}
    </div>
  );
}
