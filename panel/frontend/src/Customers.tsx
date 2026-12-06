import { FormEvent, useState } from 'react';
import {
  AccessMe, api, ApiError, AvailablePools, BillingSettings, Credit, decimalText, formatMicros, formatMinor, formatTime,
  HOURS_PER_MONTH, holdsGlobally, ManagedAccount, parseDecimal, Plan, Pool, useApi,
} from './api';
import { ErrorLine, StateView, useAction } from './ui';

/**
 * Sub-accounts and what they are sold. A reseller sees its customers and
 * plans; an installation admin sees resellers, the platform's own customers
 * and every plan.
 */
export function Customers({ me }: { me?: AccessMe }) {
  const settings = useApi<BillingSettings>('/billing/settings');
  const plans = useApi<Plan[]>(holdsGlobally(me, 'plans:manage') ? '/plans' : null);
  const isAdmin = me?.superuser === true;
  if (!settings.data) return <section className="panel"><StateView state={settings} /></section>;
  return <>
    <Accounts isAdmin={isAdmin} plans={plans.data ?? []} settings={settings.data} onChanged={plans.reload} />
    {holdsGlobally(me, 'plans:manage') && <Plans isAdmin={isAdmin} plans={plans} settings={settings.data} />}
  </>;
}

function Accounts({ isAdmin, plans, settings, onChanged }: {
  isAdmin: boolean; plans: Plan[]; settings: BillingSettings;
  /** An account was created, changed or deleted (the plans' account counts moved). */
  onChanged: () => void;
}) {
  const list = useApi<ManagedAccount[]>('/customers');
  const accounts = { ...list, reload: () => { list.reload(); onChanged(); } };
  const [creating, setCreating] = useState(false);
  const [crediting, setCrediting] = useState<ManagedAccount>();
  const [message, setMessage] = useState<string>();
  const action = useAction();
  const money = (minor: number) => formatMinor(minor, settings.currency, settings.minor_decimals);
  const resellers = (accounts.data ?? []).filter((a) => a.account_kind === 'reseller');
  /** Plans an account may hold: those of its own reseller, or the platform's. */
  const plansFor = (a: ManagedAccount) => {
    const tenant = resellers.some((r) => r.id === a.parent_user_id) ? a.parent_user_id : null;
    return plans.filter((p) => (isAdmin ? p.tenant_id === tenant : true));
  };

  const patch = (a: ManagedAccount, body: Record<string, unknown>) => action.run(async () => {
    await api(`/customers/${a.id}`, { method: 'PATCH', body });
    accounts.reload();
  });
  const setLimit = (a: ManagedAccount) => {
    const text = window.prompt(
      `Credit limit for ${a.username} in ${settings.currency} (empty for none). When the account owes more than this, it cannot reserve new resources:`,
      a.credit_limit_minor === null ? '' : decimalText(a.credit_limit_minor, settings.minor_decimals));
    if (text === null) return;
    if (text.trim() === '') { patch(a, { credit_limit_minor: null }); return; }
    const minor = parseDecimal(text, settings.minor_decimals);
    if (minor === null) { action.fail(`Enter an amount like 100 or 99.50 (${settings.minor_decimals} decimals at most).`); return; }
    patch(a, { credit_limit_minor: minor });
  };
  const toggleSuspend = (a: ManagedAccount) => {
    if (!a.suspended && !window.confirm(
      `Suspend ${a.username}? They are signed out and cannot sign in, use API keys or reserve resources${a.account_kind === 'reseller' ? ', and neither can their customers' : ''}. Running services keep running and keep being billed.`)) return;
    patch(a, { suspended: !a.suspended });
  };
  /** A reseller's customer keeps a plan while it runs services: without one they would be billed at nothing. */
  const needsPlan = (a: ManagedAccount) => a.account_kind === 'customer' && a.plan_id !== null && a.services > 0
    && (isAdmin ? resellers.some((r) => r.id === a.parent_user_id) : true);
  const remove = (a: ManagedAccount) => {
    if (!window.confirm(`Delete ${a.username}? This cannot be undone.`)) return;
    setMessage(undefined);
    action.run(async () => {
      try {
        await api(`/customers/${a.id}`, { method: 'DELETE' });
      } catch (error) {
        // The account still runs something: offer to close it with all of
        // it, after the username is typed. A reseller with customers is
        // refused either way.
        if (!(error instanceof ApiError && error.status === 409 && /delete them first/.test(error.message)) || a.customers > 0) throw error;
        const typed = window.prompt(
          `${a.username} still has ${a.projects} project(s) and ${a.services} service(s). Closing the account deletes all of them: `
          + 'containers and volumes data are removed from their servers and billing of its units stops. '
          + `Type ${a.username} to close the account with everything it runs.`);
        if (typed === null) return;
        if (typed.trim() !== a.username) throw new Error('The username did not match; nothing was deleted.');
        const closed = await api<{ services: string[]; sites: string[]; projects: number }>(`/customers/${a.id}?delete_resources=true`, { method: 'DELETE' });
        setMessage(`Closed ${a.username} with ${closed.services.length} service(s) and ${closed.projects} project(s).`);
      }
      accounts.reload();
    });
  };

  return <section className="panel">
    <div className="panel-title">
      <h2>{isAdmin ? 'Resellers and customers' : 'Customers'}</h2>
      <button className="action" onClick={() => setCreating((c) => !c)}>{creating ? 'Close' : isAdmin ? 'New account' : 'New customer'}</button>
    </div>
    <p className="hint">{isAdmin
      ? 'A reseller manages its own customers, plans and prices inside the pools you open to it under Pools, and never sees another reseller. Customers you create here belong to the platform and use the platform plans below.'
      : 'Your customers sign in to this panel and see only their own projects. A customer needs a plan before it can create anything; the plan sets its quota, pools and price.'}
      {' '}Deleting an account that still owns projects or services closes it with all of them, after you type its name.</p>
    {creating && <CreateAccount isAdmin={isAdmin} plans={plans} resellers={resellers}
      onCreated={() => { setCreating(false); accounts.reload(); }} />}
    {crediting && <AddCredit account={crediting} settings={settings} onDone={() => { setCrediting(undefined); accounts.reload(); }} />}
    <StateView state={accounts} />
    <ErrorLine error={action.error} />
    {message && <p className="state" role="status">{message}</p>}
    {accounts.data?.length === 0 && <p className="state">No accounts yet.</p>}
    {accounts.data && accounts.data.length > 0 && <table><thead><tr>
      <th>Account</th><th>Plan</th><th>In use</th><th>Credit limit</th><th />
    </tr></thead><tbody>
      {accounts.data.map((a) => <tr key={a.id}>
        <td><strong className="mono">{a.username}</strong>
          {a.account_kind === 'reseller' && <> <span className="badge running">reseller</span></>}
          {a.suspended && <> <span className="badge failed">suspended</span></>}
          {a.allocation_blocked && <> <span className="badge failed">over credit limit</span></>}
          <div className="small muted">{a.email}{isAdmin && a.account_kind === 'customer' && resellers.some((r) => r.id === a.parent_user_id) ? ` · customer of ${a.parent_username}` : ''}</div></td>
        <td>{a.account_kind === 'reseller' ? <span className="muted small">{a.customers} customers</span>
          : <select aria-label={`Plan of ${a.username}`} value={a.plan_id ?? ''} disabled={action.busy}
              title={needsPlan(a) ? `${a.username} runs ${a.services} service(s): without a plan they would be billed at nothing while you pay wholesale. Delete them first, or pick another plan.` : undefined}
              onChange={(e) => patch(a, { plan_id: e.target.value || null })}>
            <option value="" disabled={needsPlan(a)}>{needsPlan(a) ? 'no plan (services still run)' : 'no plan'}</option>
            {plansFor(a).map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
          </select>}</td>
        <td className="small">{a.units} units · {a.services} services · {a.projects} projects</td>
        <td className="small">{a.credit_limit_minor === null ? '—' : money(a.credit_limit_minor)}</td>
        <td className="actions">
          {a.account_kind === 'customer' && <button className="link" disabled={action.busy} onClick={() => setLimit(a)}>credit limit</button>}
          {a.account_kind === 'customer' && <button className="link" disabled={action.busy} onClick={() => setCrediting(a)}>record payment</button>}
          <button className="link" disabled={action.busy} onClick={() => toggleSuspend(a)}>{a.suspended ? 'resume' : 'suspend'}</button>
          <button className="link danger" disabled={action.busy} onClick={() => remove(a)}>delete</button>
        </td>
      </tr>)}
    </tbody></table>}
  </section>;
}

function CreateAccount({ isAdmin, plans, resellers, onCreated }: {
  isAdmin: boolean; plans: Plan[]; resellers: ManagedAccount[]; onCreated: () => void;
}) {
  const [kind, setKind] = useState<'customer' | 'reseller'>('customer');
  const [username, setUsername] = useState('');
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [resellerId, setResellerId] = useState('');
  const [planId, setPlanId] = useState('');
  const action = useAction();
  const offered = plans.filter((p) => (isAdmin ? p.tenant_id === (resellerId || null) : true));
  const submit = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      await api('/customers', {
        method: 'POST',
        body: {
          username: username.trim(), email: email.trim(), password, account_kind: kind,
          reseller_id: kind === 'customer' && resellerId ? resellerId : undefined,
          plan_id: kind === 'customer' && planId ? planId : undefined,
        },
      });
      onCreated();
    });
  };
  return <form className="card" onSubmit={submit} aria-label="New account">
    {isAdmin && <div className="segmented" role="group" aria-label="Account kind">
      <button type="button" className={kind === 'customer' ? 'selected' : ''} onClick={() => setKind('customer')}>Customer</button>
      <button type="button" className={kind === 'reseller' ? 'selected' : ''} onClick={() => setKind('reseller')}>Reseller</button>
    </div>}
    <div className="grid2">
      <label>Username<input required className="mono" autoComplete="off" pattern="[a-z][a-z0-9_\-]{2,31}"
        title="3 to 32 lowercase letters, digits, - or _, starting with a letter" value={username} onChange={(e) => setUsername(e.target.value)} /></label>
      <label>Email<input required type="email" autoComplete="off" value={email} onChange={(e) => setEmail(e.target.value)} /></label>
      <label>Password <span className="muted small">(at least 12 characters)</span>
        <input required type="password" autoComplete="new-password" minLength={12} value={password} onChange={(e) => setPassword(e.target.value)} /></label>
      {kind === 'customer' && isAdmin && resellers.length > 0 && <label>Belongs to
        <select aria-label="Belongs to" value={resellerId} onChange={(e) => { setResellerId(e.target.value); setPlanId(''); }}>
          <option value="">the platform</option>
          {resellers.map((r) => <option key={r.id} value={r.id}>reseller {r.username}</option>)}
        </select></label>}
      {kind === 'customer' && <label>Plan
        <select aria-label="Plan" value={planId} onChange={(e) => setPlanId(e.target.value)}>
          <option value="">no plan yet</option>
          {offered.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
        </select></label>}
    </div>
    {kind === 'reseller' && <p className="hint">Open at least one pool to the reseller under Pools afterwards; until then it can place nothing.</p>}
    <ErrorLine error={action.error} />
    <button className="action" disabled={action.busy}>{action.busy ? 'Creating…' : kind === 'reseller' ? 'Create reseller' : 'Create customer'}</button>
  </form>;
}

function AddCredit({ account, settings, onDone }: { account: ManagedAccount; settings: BillingSettings; onDone: () => void }) {
  const credits = useApi<Credit[]>(`/customers/${account.id}/credits`);
  const [amount, setAmount] = useState('');
  const [note, setNote] = useState('');
  const action = useAction();
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const negative = amount.trim().startsWith('-');
    const minor = parseDecimal(amount.trim().replace(/^-/, ''), settings.minor_decimals);
    if (minor === null || minor === 0) { action.fail('Enter an amount like 50 or 49.90; a leading minus corrects an earlier entry.'); return; }
    action.run(async () => {
      await api(`/customers/${account.id}/credits`, { method: 'POST', body: { amount_minor: negative ? -minor : minor, note: note.trim() } });
      setAmount(''); setNote(''); credits.reload(); onDone();
    });
  };
  return <form className="card" onSubmit={submit} aria-label={`Record a payment for ${account.username}`}>
    <div className="panel-title"><strong>Record a payment for {account.username}</strong>
      <button type="button" className="ghost" onClick={onDone}>Close</button></div>
    <p className="hint">The panel takes no payments itself. Record what you received; it lowers what the account owes and lifts a reached credit limit.</p>
    <div className="grid2">
      <label>Amount ({settings.currency})<input required inputMode="decimal" aria-label="Amount" value={amount} onChange={(e) => setAmount(e.target.value)} /></label>
      <label>Note <span className="muted small">(optional)</span><input maxLength={200} value={note} onChange={(e) => setNote(e.target.value)} /></label>
    </div>
    <ErrorLine error={action.error} />
    <button className="action" disabled={action.busy}>Record</button>
    {credits.data && credits.data.length > 0 && <table><thead><tr><th>When</th><th>Amount</th><th>Note</th></tr></thead><tbody>
      {credits.data.map((c) => <tr key={c.id}><td className="small">{formatTime(c.created_at)}</td>
        <td>{formatMinor(c.amount_minor, settings.currency, settings.minor_decimals)}</td><td className="small">{c.note}</td></tr>)}
    </tbody></table>}
  </form>;
}

type PlanForm = { name: string; units: string; services: string; projects: string; price: string; fee: string; pools: string[] };
const NEW_PLAN: PlanForm = { name: '', units: '8', services: '10', projects: '3', price: '', fee: '', pools: [] };

function Plans({ isAdmin, plans, settings }: { isAdmin: boolean; plans: ReturnType<typeof useApi<Plan[]>>; settings: BillingSettings }) {
  // A reseller offers the pools opened to it; an admin every pool.
  const adminPools = useApi<Pool[]>(isAdmin ? '/pools' : null);
  const ownPools = useApi<AvailablePools>(isAdmin ? null : '/pools/available');
  const pools: { id: string; name: string; wholesale?: number }[] = isAdmin
    ? (adminPools.data ?? []).map((p) => ({ id: p.id, name: p.name }))
    : (ownPools.data?.pools ?? []).map((p) => ({ id: p.id, name: p.name, wholesale: p.unit_price_micros }));
  const [editing, setEditing] = useState<{ id?: string; form: PlanForm }>();
  const action = useAction();

  const edit = (plan: Plan) => setEditing({
    id: plan.id,
    form: {
      name: plan.name, units: String(plan.max_units), services: String(plan.max_services), projects: String(plan.max_projects),
      price: decimalText(plan.unit_price_micros, 6), fee: decimalText(plan.monthly_fee_minor, settings.minor_decimals), pools: plan.pool_ids,
    },
  });
  const remove = (plan: Plan) => {
    if (!window.confirm(`Delete plan ${plan.name}?`)) return;
    action.run(async () => { await api(`/plans/${plan.id}`, { method: 'DELETE' }); plans.reload(); });
  };
  const save = (event: FormEvent) => {
    event.preventDefault();
    if (!editing) return;
    const { form } = editing;
    const price = parseDecimal(form.price || '0', 6);
    const fee = parseDecimal(form.fee || '0', settings.minor_decimals);
    if (price === null) { action.fail('Price per unit-hour: a number like 0.004, at most 6 decimals.'); return; }
    if (fee === null) { action.fail(`Monthly fee: a number with at most ${settings.minor_decimals} decimals.`); return; }
    action.run(async () => {
      await api(editing.id ? `/plans/${editing.id}` : '/plans', {
        method: editing.id ? 'PUT' : 'POST',
        body: {
          name: form.name.trim(), max_units: Number(form.units), max_services: Number(form.services), max_projects: Number(form.projects),
          unit_price_micros: price, monthly_fee_minor: fee, pool_ids: form.pools,
        },
      });
      setEditing(undefined); plans.reload();
    });
  };
  const set = (patch: Partial<PlanForm>) => editing && setEditing({ ...editing, form: { ...editing.form, ...patch } });
  const previewPrice = editing ? parseDecimal(editing.form.price || '0', 6) : null;

  return <section className="panel">
    <div className="panel-title">
      <h2>Plans</h2>
      <button className="action" onClick={() => setEditing(editing ? undefined : { form: NEW_PLAN })}>{editing ? 'Close' : 'New plan'}</button>
    </div>
    <p className="hint">A plan is what an account may reserve (units of 128 MiB memory with their CPU share, services, projects), in which pools, and at what price per unit and hour. Lowering a quota never stops running services; it only refuses growth. A new price applies from the next hour.</p>
    {editing && <form className="card" onSubmit={save} aria-label={editing.id ? 'Edit plan' : 'New plan'}>
      <div className="grid3">
        <label>Name<input required maxLength={60} placeholder="Starter" value={editing.form.name} onChange={(e) => set({ name: e.target.value })} /></label>
        <label>Price per unit-hour ({settings.currency})<input inputMode="decimal" aria-label="Price per unit-hour" placeholder="0.004" value={editing.form.price} onChange={(e) => set({ price: e.target.value })} /></label>
        <label>Monthly fee ({settings.currency})<input inputMode="decimal" aria-label="Monthly fee" placeholder="0" value={editing.form.fee} onChange={(e) => set({ fee: e.target.value })} /></label>
      </div>
      <div className="grid3">
        <label>Max units (128 MiB each)<input required type="number" min={1} max={1000000} aria-label="Max units" value={editing.form.units} onChange={(e) => set({ units: e.target.value })} /></label>
        <label>Max services<input required type="number" min={1} max={100000} aria-label="Max services" value={editing.form.services} onChange={(e) => set({ services: e.target.value })} /></label>
        <label>Max projects<input required type="number" min={1} max={100000} aria-label="Max projects" value={editing.form.projects} onChange={(e) => set({ projects: e.target.value })} /></label>
      </div>
      <fieldset><legend>Pools the plan may use</legend>
        {pools.length === 0 && <p className="state">{isAdmin ? 'Create a pool under Pools first.' : 'No pool is open to your account yet. Ask the platform administrator.'}</p>}
        {pools.map((p) => <label className="check" key={p.id}>
          <input type="checkbox" checked={editing.form.pools.includes(p.id)}
            onChange={(e) => set({ pools: e.target.checked ? [...editing.form.pools, p.id] : editing.form.pools.filter((id) => id !== p.id) })} /> {p.name}
          {p.wholesale !== undefined && <span className="muted small"> · you pay {formatMicros(p.wholesale, settings.currency)} per unit-hour
            {previewPrice !== null && previewPrice > 0 ? `, margin ${formatMicros(previewPrice - p.wholesale, settings.currency)}` : ''}</span>}
        </label>)}
      </fieldset>
      {previewPrice !== null && previewPrice > 0 && <p className="hint" role="status">One unit costs a customer about {formatMicros(previewPrice * HOURS_PER_MONTH, settings.currency)} per month.</p>}
      <ErrorLine error={action.error} />
      <button className="action" disabled={action.busy}>{action.busy ? 'Saving…' : editing.id ? 'Save plan' : 'Create plan'}</button>
    </form>}
    <StateView state={plans} />
    {!editing && <ErrorLine error={action.error} />}
    {plans.data?.length === 0 && <p className="state">No plans yet.</p>}
    {plans.data && plans.data.length > 0 && <table><thead><tr>
      <th>Plan</th><th>Quota</th><th>Per unit-hour</th><th>Monthly fee</th><th>Accounts</th><th />
    </tr></thead><tbody>
      {plans.data.map((plan) => <tr key={plan.id}>
        <td><strong>{plan.name}</strong>{isAdmin && <div className="small muted">{plan.tenant_username ? `reseller ${plan.tenant_username}` : 'platform'}</div>}
          <div className="small muted">{plan.pool_ids.length === 0 ? 'no pool: nothing can be placed' : `${plan.pool_ids.length} pool${plan.pool_ids.length === 1 ? '' : 's'}`}</div></td>
        <td className="small">{plan.max_units} units · {plan.max_services} services · {plan.max_projects} projects</td>
        <td>{formatMicros(plan.unit_price_micros, settings.currency)}</td>
        <td>{formatMinor(plan.monthly_fee_minor, settings.currency, settings.minor_decimals)}</td>
        <td>{plan.accounts}</td>
        <td className="actions">
          <button className="link" disabled={action.busy} onClick={() => edit(plan)}>edit</button>
          <button className="link danger" disabled={action.busy || plan.accounts > 0} title={plan.accounts > 0 ? 'Accounts still hold this plan' : undefined} onClick={() => remove(plan)}>delete</button>
        </td>
      </tr>)}
    </tbody></table>}
  </section>;
}
