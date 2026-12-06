import { FormEvent, useState } from 'react';
import {
  api, BillingSettings, decimalText, formatMicros, ManagedAccount, parseDecimal, Pool, Server, useApi,
} from './api';
import { ErrorLine, StateView, useAction } from './ui';

/**
 * Server pools (admin): which servers form a pool, which resellers may use
 * it, and the wholesale price each reseller pays per unit and hour.
 */
export function Pools() {
  const pools = useApi<Pool[]>('/pools');
  const servers = useApi<Server[]>('/servers');
  const accounts = useApi<ManagedAccount[]>('/customers');
  const settings = useApi<BillingSettings>('/billing/settings');
  const [creating, setCreating] = useState(false);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const action = useAction();
  const currency = settings.data?.currency ?? '';
  const resellers = (accounts.data ?? []).filter((a) => a.account_kind === 'reseller');

  const create = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      await api('/pools', { method: 'POST', body: { name: name.trim(), description: description.trim() } });
      setName(''); setDescription(''); setCreating(false); pools.reload();
    });
  };

  return <section className="panel">
    <div className="panel-title">
      <h2>Server pools</h2>
      <button className="action" onClick={() => setCreating((c) => !c)}>{creating ? 'Close' : 'New pool'}</button>
    </div>
    <p className="hint">A pool groups servers (a region, or a hardware class). Open a pool to a reseller with a wholesale price; the reseller then chooses which of its plans may use it. Customers only ever see pools of their plan. Set what each server offers under Servers. Services never move when a pool changes.</p>
    {creating && <form className="card" onSubmit={create}>
      <div className="grid2">
        <label>Name<input required maxLength={60} placeholder="EU West" value={name} onChange={(e) => setName(e.target.value)} /></label>
        <label>Description <span className="muted small">(optional)</span><input maxLength={300} value={description} onChange={(e) => setDescription(e.target.value)} /></label>
      </div>
      <ErrorLine error={action.error} />
      <button className="action" disabled={action.busy}>{action.busy ? 'Creating…' : 'Create pool'}</button>
    </form>}
    <StateView state={pools} />
    {!creating && <ErrorLine error={action.error} />}
    {pools.data?.length === 0 && <p className="state">No pools yet. Without a pool, only administrators and accounts without a plan can place services.</p>}
    {pools.data?.map((pool) => <PoolCard key={pool.id} pool={pool} servers={servers.data ?? []} resellers={resellers}
      currency={currency} onChanged={() => { pools.reload(); servers.reload(); }} />)}
  </section>;
}

function PoolCard({ pool, servers, resellers, currency, onChanged }: {
  pool: Pool; servers: Server[]; resellers: ManagedAccount[]; currency: string; onChanged: () => void;
}) {
  const action = useAction();
  const [reseller, setReseller] = useState('');
  const [price, setPrice] = useState('');
  const members = new Set(pool.servers.map((s) => s.id));
  const elsewhere = (s: Server) => s.pool_id !== null && s.pool_id !== pool.id;

  const toggle = (id: string) => action.run(async () => {
    const next = members.has(id) ? [...members].filter((m) => m !== id) : [...members, id];
    await api(`/pools/${pool.id}/servers`, { method: 'PUT', body: { server_ids: next } });
    onChanged();
  });
  const setWholesale = (resellerId: string, text: string) => {
    const micros = parseDecimal(text, 6);
    if (micros === null) { action.fail('Enter a price like 0.0025 (at most 6 decimals).'); return; }
    action.run(async () => {
      await api(`/pools/${pool.id}/resellers/${resellerId}`, { method: 'PUT', body: { unit_price_micros: micros } });
      setReseller(''); setPrice(''); onChanged();
    });
  };
  const open = (event: FormEvent) => { event.preventDefault(); setWholesale(reseller, price); };
  const reprice = (resellerId: string, username: string, current: number) => {
    const text = window.prompt(`Wholesale price per unit-hour for ${username} in ${pool.name} (${currency}):`, decimalText(current, 6));
    if (text !== null) setWholesale(resellerId, text);
  };
  const close = (resellerId: string, username: string) => {
    if (!window.confirm(`Close ${pool.name} to ${username}? Its plans lose this pool; services already placed stay and keep being billed.`)) return;
    action.run(async () => { await api(`/pools/${pool.id}/resellers/${resellerId}`, { method: 'DELETE' }); onChanged(); });
  };
  const remove = () => {
    if (!window.confirm(`Delete pool ${pool.name}? Its servers keep their services but leave the pool.`)) return;
    action.run(async () => { await api(`/pools/${pool.id}`, { method: 'DELETE' }); onChanged(); });
  };

  return <article className="card" aria-label={`Pool ${pool.name}`}>
    <div className="panel-title">
      <strong>{pool.name}</strong>
      <button className="link danger" disabled={action.busy} onClick={remove}>delete pool</button>
    </div>
    {pool.description && <p className="hint">{pool.description}</p>}
    <fieldset><legend>Servers</legend>
      {servers.length === 0 && <p className="state">No servers.</p>}
      {servers.map((s) => {
        const inPool = pool.servers.find((m) => m.id === s.id);
        return <label className="check" key={s.id}>
          <input type="checkbox" checked={members.has(s.id)} disabled={action.busy} onChange={() => toggle(s.id)} /> {s.name}
          <span className="muted small"> · {s.status}
            {inPool ? ` · ${inPool.capacity_units === null ? 'no capacity set' : `${inPool.reserved_units} of ${inPool.capacity_units} units reserved`}` : ''}
            {elsewhere(s) ? ' · in another pool (ticking moves it here)' : ''}</span>
        </label>;
      })}
    </fieldset>
    <fieldset><legend>Resellers and wholesale price</legend>
      {pool.resellers.length === 0 && <p className="state">Not open to any reseller.</p>}
      {pool.resellers.length > 0 && <table><thead><tr><th>Reseller</th><th>Per unit-hour</th><th /></tr></thead><tbody>
        {pool.resellers.map((r) => <tr key={r.reseller_id}>
          <td className="mono">{r.username}</td>
          <td>{formatMicros(r.unit_price_micros, currency)}</td>
          <td className="actions">
            <button className="link" disabled={action.busy} onClick={() => reprice(r.reseller_id, r.username, r.unit_price_micros)}>change price</button>
            <button className="link danger" disabled={action.busy} onClick={() => close(r.reseller_id, r.username)}>close</button>
          </td>
        </tr>)}
      </tbody></table>}
      <form className="inline-form" onSubmit={open} aria-label={`Open ${pool.name} to a reseller`}>
        <select required aria-label="Reseller" value={reseller} onChange={(e) => setReseller(e.target.value)}>
          <option value="">Open to reseller…</option>
          {resellers.filter((r) => !pool.resellers.some((p) => p.reseller_id === r.id)).map((r) => <option key={r.id} value={r.id}>{r.username}</option>)}
        </select>
        <input required aria-label="Wholesale price per unit-hour" inputMode="decimal" placeholder={`price per unit-hour (${currency})`}
          value={price} onChange={(e) => setPrice(e.target.value)} />
        <button className="action" disabled={action.busy}>Open</button>
      </form>
    </fieldset>
    <ErrorLine error={action.error} />
  </article>;
}
