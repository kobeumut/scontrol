import { FormEvent, useState } from 'react';
import {
  AccessMe, api, BillingAccount, BillingSettings, formatMicros, formatMinor, formatTime, formatUnitHours, holdsGlobally,
  ManagedAccount, ResellerCost, Statement, TenantSummary, useApi,
} from './api';
import { ErrorLine, StateView, useAction } from './ui';

const thisMonth = () => new Date().toISOString().slice(0, 7);

/** A quota as "used of max" with a bar; red when full. */
function Quota({ label, used, max }: { label: string; used: number; max: number }) {
  const full = used >= max;
  return <div className="quota" aria-label={`${label}: ${used} of ${max}`}>
    <div className="small"><strong>{used}</strong> of {max} {label}{full && <> <span className="badge failed">full</span></>}</div>
    <progress value={Math.min(used, max)} max={max} />
  </div>;
}

/**
 * Usage and money: an account's own plan, quota, balance and monthly
 * statement; for a reseller or admin also the month of their customers.
 */
export function Billing({ me }: { me?: AccessMe }) {
  const account = useApi<BillingAccount>('/billing/account');
  const [month, setMonth] = useState(thisMonth);
  const manages = holdsGlobally(me, 'customers:manage');
  const isAdmin = me?.superuser === true;
  const data = account.data;
  const money = (minor: number) => data ? formatMinor(minor, data.settings.currency, data.settings.minor_decimals) : '';

  return <>
    <section className="panel">
      <div className="panel-title">
        <h2>Usage and billing</h2>
        <label className="inline">Month <input type="month" aria-label="Month" value={month} max={thisMonth()} onChange={(e) => e.target.value && setMonth(e.target.value)} /></label>
      </div>
      <StateView state={account} />
      {data && <>
        {data.balance.blocked && <p className="state error" role="alert">
          Your account owes {money(data.balance.outstanding_minor)}, above its credit limit of {money(data.balance.credit_limit_minor ?? 0)}. New services and scaling up are refused until a payment is recorded; what runs keeps running.</p>}
        {data.plan ? <div className="card" aria-label="Plan and quota">
          <strong>Plan {data.plan.name}</strong>
          <Quota label="units (128 MiB each)" used={data.usage.units} max={data.plan.max_units} />
          <Quota label="services" used={data.usage.services} max={data.plan.max_services} />
          <Quota label="projects" used={data.usage.projects} max={data.plan.max_projects} />
          <p className="hint">{formatMicros(data.plan.unit_price_micros, data.settings.currency)} per unit and hour
            {data.plan.monthly_fee_minor > 0 ? `, plus ${money(data.plan.monthly_fee_minor)} per month` : ''}. A unit is billed for as long as its service exists, running or stopped; delete a service or scale it down to stop paying for it.</p>
        </div> : <p className="hint">{data.account_kind === 'reseller'
          ? 'You pay the wholesale price of each pool for everything your customers and you run. Your own services appear below at no retail charge.'
          : data.managed ? 'Your account has no plan yet. Ask your provider.'
          : 'This account has no plan: nothing it runs is limited or billed.'}</p>}
        {(data.managed || data.balance.outstanding_minor !== 0) && <p className="state" role="status" aria-label="Balance">
          Balance: <strong>{data.balance.outstanding_minor > 0 ? `${money(data.balance.outstanding_minor)} owed` : `${money(-data.balance.outstanding_minor)} in credit`}</strong>
          {data.balance.credit_limit_minor !== null && <> · credit limit {money(data.balance.credit_limit_minor)}</>}
          {' '}· usage metered up to {formatTime(data.settings.metered_through)}</p>}
        <StatementView path={`/billing/statement?month=${month}`} title="Statement" />
      </>}
    </section>
    {manages && <Summary month={month} isAdmin={isAdmin} />}
    {holdsGlobally(me, 'pools:manage') && <ResellerCosts month={month} />}
    {isAdmin && data && <Settings settings={data.settings} onSaved={account.reload} />}
  </>;
}

function StatementView({ path, title }: { path: string; title: string }) {
  const statement = useApi<Statement>(path);
  const s = statement.data;
  const money = (minor: number) => s ? formatMinor(minor, s.currency, s.minor_decimals) : '';
  return <div aria-label={title}>
    <h3>{title} {s?.month}{s && !s.closed && <> <span className="badge running">month in progress</span></>}</h3>
    <StateView state={statement} />
    {s && s.lines.length === 0 && s.monthly_fee_minor === 0 && <p className="state">No usage recorded for this month.</p>}
    {s && (s.lines.length > 0 || s.monthly_fee_minor > 0) && <table><thead><tr><th>Service</th><th>Usage</th><th>Amount</th></tr></thead><tbody>
      {s.lines.map((line) => <tr key={line.service_id}>
        <td className="mono">{line.service_slug}</td>
        <td className="small">{formatUnitHours(line.unit_seconds)}</td>
        <td>{formatMicros(line.amount_micros, s.currency)}</td>
      </tr>)}
      {s.monthly_fee_minor > 0 && <tr><td>Monthly fee{s.plan_name ? ` (${s.plan_name})` : ''}</td><td /><td>{money(s.monthly_fee_minor)}</td></tr>}
      <tr><td><strong>Total</strong></td><td className="small muted">usage is added up, then rounded once</td><td><strong>{money(s.total_minor)}</strong></td></tr>
    </tbody></table>}
  </div>;
}

/** A reseller's (or the platform's) month: revenue, wholesale cost, margin. */
function Summary({ month, isAdmin }: { month: string; isAdmin: boolean }) {
  const accounts = useApi<ManagedAccount[]>(isAdmin ? '/customers' : null);
  const [resellerId, setResellerId] = useState('');
  const [opened, setOpened] = useState<string>();
  const summary = useApi<TenantSummary>(`/billing/summary?month=${month}${resellerId ? `&reseller_id=${resellerId}` : ''}`);
  const s = summary.data;
  const money = (minor: number) => s ? formatMinor(minor, s.currency, s.minor_decimals) : '';
  const resellers = (accounts.data ?? []).filter((a) => a.account_kind === 'reseller');
  return <section className="panel">
    <div className="panel-title">
      <h2>{isAdmin ? (resellerId ? 'Reseller month' : 'Platform customers') : 'Customers and revenue'}</h2>
      {isAdmin && resellers.length > 0 && <label className="inline">View
        <select aria-label="Tenant" value={resellerId} onChange={(e) => { setResellerId(e.target.value); setOpened(undefined); }}>
          <option value="">platform customers</option>
          {resellers.map((r) => <option key={r.id} value={r.id}>reseller {r.username}</option>)}
        </select></label>}
    </div>
    <StateView state={summary} />
    {s && <>
      <p className="state" role="status" aria-label="Revenue summary">
        Revenue <strong>{money(s.revenue_minor)}</strong>
        {(s.tenant_id !== null || s.cost_minor > 0) && <> · wholesale cost <strong>{money(s.cost_minor)}</strong> · margin <strong>{money(s.margin_minor)}</strong></>}
      </p>
      {s.customers.length === 0 ? <p className="state">No customer usage recorded for {s.month}.</p>
        : <table><thead><tr><th>Customer</th><th>Usage</th><th>Fee</th><th>Total</th><th /></tr></thead><tbody>
          {s.customers.map((c) => <tr key={c.user_id}>
            <td className="mono">{c.username ?? 'deleted account'}</td>
            <td className="small">{formatUnitHours(c.unit_seconds)} · {formatMicros(c.usage_micros, s.currency)}</td>
            <td>{money(c.monthly_fee_minor)}</td>
            <td><strong>{money(c.total_minor)}</strong></td>
            <td className="actions">{c.username && <button className="link" onClick={() => setOpened(opened === c.user_id ? undefined : c.user_id)}>{opened === c.user_id ? 'hide' : 'statement'}</button>}</td>
          </tr>)}
        </tbody></table>}
      {opened && <StatementView path={`/billing/statement?month=${month}&user_id=${opened}`}
        title={`Statement of ${s.customers.find((c) => c.user_id === opened)?.username ?? ''}`} />}
      {s.pools.length > 0 && s.tenant_id !== null && <>
        <h3>Wholesale cost by pool</h3>
        <table><thead><tr><th>Pool</th><th>Usage</th><th>Cost</th></tr></thead><tbody>
          {s.pools.map((p) => <tr key={p.pool_id ?? 'none'}>
            <td>{p.pool_name ?? 'no pool'}</td><td className="small">{formatUnitHours(p.unit_seconds)}</td>
            <td>{formatMicros(p.cost_micros, s.currency)}</td>
          </tr>)}
        </tbody></table>
      </>}
    </>}
  </section>;
}

function ResellerCosts({ month }: { month: string }) {
  const costs = useApi<ResellerCost[]>(`/billing/resellers?month=${month}`);
  const settings = useApi<BillingSettings>('/billing/settings');
  return <section className="panel">
    <div className="panel-title"><h2>What resellers owe</h2></div>
    <p className="hint">Wholesale: every unit-hour a reseller and its customers held in a pool, at the price you set for that reseller there.</p>
    <StateView state={costs} />
    {costs.data?.length === 0 && <p className="state">No reseller usage recorded for {month}.</p>}
    {costs.data && costs.data.length > 0 && settings.data && <table><thead><tr><th>Reseller</th><th>Usage</th><th>Owed</th></tr></thead><tbody>
      {costs.data.map((c) => <tr key={c.reseller_id}>
        <td className="mono">{c.username ?? 'deleted account'}</td><td className="small">{formatUnitHours(c.unit_seconds)}</td>
        <td><strong>{formatMinor(c.cost_minor, settings.data!.currency, settings.data!.minor_decimals)}</strong></td>
      </tr>)}
    </tbody></table>}
  </section>;
}

function Settings({ settings, onSaved }: { settings: BillingSettings; onSaved: () => void }) {
  const [currency, setCurrency] = useState(settings.currency);
  const [decimals, setDecimals] = useState(settings.minor_decimals);
  const [cpu, setCpu] = useState(settings.cpu_millis_per_unit);
  const [units, setUnits] = useState(settings.default_units);
  const [saved, setSaved] = useState(false);
  const action = useAction();
  const save = (event: FormEvent) => {
    event.preventDefault();
    setSaved(false);
    action.run(async () => {
      await api('/billing/settings', { method: 'PUT', body: { currency, minor_decimals: decimals, cpu_millis_per_unit: cpu, default_units: units } });
      setSaved(true); onSaved();
    });
  };
  return <section className="panel">
    <div className="panel-title"><h2>Unit and currency</h2></div>
    <form className="card" onSubmit={save} aria-label="Billing settings">
      <div className="grid2">
        <label>Currency (ISO code)<input required className="mono" pattern="[A-Z]{3}" maxLength={3} aria-label="Currency" value={currency} onChange={(e) => setCurrency(e.target.value.toUpperCase())} /></label>
        <label>Decimals of the minor unit<input required type="number" min={0} max={4} aria-label="Minor decimals" value={decimals} onChange={(e) => setDecimals(Number(e.target.value))} /></label>
        <label>CPU per unit (thousandths of a core)<input required type="number" min={10} max={4000} aria-label="CPU per unit" value={cpu} onChange={(e) => setCpu(Number(e.target.value))} />
          <span className="small muted">one unit = 128 MiB memory + this much CPU</span></label>
        <label>Default units of a new service<input required type="number" min={1} max={512} aria-label="Default units" value={units} onChange={(e) => setUnits(Number(e.target.value))} /></label>
      </div>
      <p className="hint">Set the currency and its decimals before the first plan or customer: once usage, a fee, a payment or a plan is recorded, they cannot change (stored amounts are not converted, and a changed scale would add them up wrongly). The CPU share applies to reservations made or changed afterwards.</p>
      <ErrorLine error={action.error} />
      {saved && <p className="state" role="status">Saved.</p>}
      <button className="action" disabled={action.busy}>Save</button>
    </form>
  </section>;
}
