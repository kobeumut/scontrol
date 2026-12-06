import { useEffect } from 'react';
import {
  AvailablePools, formatCpu, formatMemory, formatMicros, HOURS_PER_MONTH, MAX_SERVICE_MEMORY_MB, RESOURCE_UNIT_MB, useApi,
} from './api';
import { placement, ServerSelect } from './Servers';

/** Size and place of a new service as its create form holds them. */
export type PlacementValue = {
  /** Resource units of 128 MiB; 0 = none named (no limit, or the plan's default). */
  units: number;
  poolId: string;
  /** `''` automatic (this host for an account without a plan), `'auto'`, or a server id. */
  serverId: string;
};

export const EMPTY_PLACEMENT: PlacementValue = { units: 0, poolId: '', serverId: '' };

/** The request fields for a {@link PlacementValue}. */
export function placementFields(value: PlacementValue): { memory_mb?: number; pool_id?: string; server_id?: string; auto_place?: boolean } {
  return {
    ...(value.units > 0 ? { memory_mb: value.units * RESOURCE_UNIT_MB } : {}),
    ...(value.poolId ? { pool_id: value.poolId } : {}),
    ...placement(value.serverId),
  };
}

/** Memory choices in whole units: every step up to 2 GiB, then doubling. */
function unitChoices(max: number): number[] {
  const choices: number[] = [];
  for (let units = 1; units <= Math.min(max, 16); units += 1) choices.push(units);
  for (let units = 24; units <= max; units = units < 32 ? 32 : units * 2) choices.push(units);
  return choices;
}

export type Placement = ReturnType<typeof useApi<AvailablePools>>;

/**
 * What placement a form has to offer: for the caller's own account, or for
 * the account that pays for `environmentId` (its project's owner). An admin
 * or a helper creating a service in a customer's project sees the
 * customer's plan, pools and prices, which is what the server applies.
 */
export function usePlacement(environmentId?: string): Placement {
  return useApi<AvailablePools>(environmentId ? `/pools/available?environment_id=${environmentId}` : '/pools/available');
}

/**
 * Memory in 128 MiB steps, the pool or server, and what it costs.
 *
 * For an account under a plan or a reseller: memory is always reserved, only
 * the account's pools and their servers are offered, and the price per hour
 * and month is shown with what is left of the plan. For any other account:
 * an optional limit and the earlier server choice.
 */
export function PlacementFields({ value, onChange, environmentId, available: given, perContainer = false, memory = 'always', recommendedUnits, containers }: {
  value: PlacementValue; onChange: (value: PlacementValue) => void;
  /** The environment the service goes to: placement follows its project's owner. */
  environmentId?: string;
  /** An already loaded {@link usePlacement} answer (the form shows other fields by it). */
  available?: Placement;
  /** The limit applies to each container (Compose files, templates). */
  perContainer?: boolean;
  /** `managed`: offer the memory choice only to an account with a plan (the form has its own limit field otherwise). */
  memory?: 'always' | 'managed';
  /** Units the application should get at least (a template's advice); fewer are warned about. */
  recommendedUnits?: number;
  /** Containers that share the units (a template's count). */
  containers?: number;
}) {
  const own = usePlacement(given ? undefined : environmentId);
  const available = given ?? own;
  const managed = available.data?.managed === true;
  const data = available.data;
  const plan = data?.plan ?? null;
  const maxUnits = Math.min(MAX_SERVICE_MEMORY_MB / RESOURCE_UNIT_MB, plan?.max_units ?? MAX_SERVICE_MEMORY_MB / RESOURCE_UNIT_MB);

  // A managed account always reserves: start from the default size, which
  // the plan may cap (a plan of one unit cannot start at two). Both the
  // default and the cap can arrive with a later answer (another environment,
  // another owner), so the choice follows them until the user picks one.
  useEffect(() => {
    if (!managed || !data) return;
    if (value.units === 0 || value.units > maxUnits) onChange({ ...value, units: Math.max(1, Math.min(data.default_units, maxUnits)) });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [managed, data?.default_units, maxUnits]);

  if (available.loading && !data) return <p className="state">Loading placement…</p>;
  if (available.error || !data) return <p className="state error" role="alert">{available.error ?? 'Placement is unavailable.'}</p>;

  if (!managed) {
    if (memory === 'managed') return <ServerSelect value={value.serverId} onChange={(serverId) => onChange({ ...value, serverId })} />;
    return <div className="grid2">
      <label>Memory limit <span className="muted small">(optional{perContainer ? ', per container' : ''})</span>
        <select aria-label="Memory" value={value.units} onChange={(e) => onChange({ ...value, units: Number(e.target.value) })}>
          <option value={0}>no limit</option>
          {unitChoices(MAX_SERVICE_MEMORY_MB / RESOURCE_UNIT_MB).map((units) =>
            <option key={units} value={units}>{formatMemory(units * RESOURCE_UNIT_MB)}</option>)}
        </select>
      </label>
      <ServerSelect value={value.serverId} onChange={(serverId) => onChange({ ...value, serverId })} />
    </div>;
  }

  const used = plan?.units_used ?? 0;
  const left = plan ? Math.max(0, plan.max_units - used) : undefined;
  const servicesLeft = plan ? plan.max_services - plan.services_used : undefined;
  const pools = data.pools;
  const pool = pools.find((p) => p.id === value.poolId) ?? (pools.length === 1 ? pools[0] : undefined);
  const servers = (pool ? pool.servers : pools.flatMap((p) => p.servers)).filter((s) => s.docker);
  const server = servers.find((s) => s.id === value.serverId);
  const fits = (s: { status: string; draining: boolean; free_units: number | null }) =>
    s.status === 'online' && !s.draining && (s.free_units === null || s.free_units >= value.units);
  const price = (pool ?? pools.find((p) => p.servers.some((s) => s.id === value.serverId)) ?? pools[0])?.unit_price_micros ?? 0;
  // The dropdown always carries the chosen size, so what is shown, what is
  // priced and what is sent never differ (the list skips sizes above 2 GiB).
  const choices = unitChoices(maxUnits);
  if (value.units > 0 && !choices.includes(value.units)) choices.push(value.units);
  choices.sort((a, b) => a - b);
  const cpu = Math.min(64000, Math.max(100, value.units * data.cpu_millis_per_unit));
  const blocked = data.blocked;
  const overQuota = left !== undefined && value.units > left;
  const noRoom = value.units > 0 && !servers.some(fits);
  const tooSmall = recommendedUnits !== undefined && value.units > 0 && value.units < recommendedUnits;

  return <fieldset aria-label="Resources and placement">
    <legend>Resources and placement</legend>
    {pools.length === 0 && <p className="state error" role="alert">
      {data.account_kind === 'reseller'
        ? 'No server pool is open to your account yet. Ask the platform administrator.'
        : 'Your account has no plan with a server pool yet. Ask your provider.'}</p>}
    <div className="grid2">
      <label>Memory{perContainer ? ' for the whole service' : ''}
        <select aria-label="Memory" value={value.units} onChange={(e) => onChange({ ...value, units: Number(e.target.value) })}>
          {choices.map((units) => <option key={units} value={units}>
            {formatMemory(units * RESOURCE_UNIT_MB)} ({units} {units === 1 ? 'unit' : 'units'})
          </option>)}
        </select>
        <span className="small muted">in steps of {RESOURCE_UNIT_MB} MiB, with {formatCpu(cpu)}</span>
      </label>
      {pools.length > 1 && <label>Pool
        <select aria-label="Pool" value={value.poolId} onChange={(e) => onChange({ ...value, poolId: e.target.value, serverId: '' })}>
          <option value="">any of my pools</option>
          {pools.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
        </select>
      </label>}
      <label>Server
        <select aria-label="Server" value={value.serverId} onChange={(e) => onChange({ ...value, serverId: e.target.value })}>
          <option value="">automatic (most free capacity)</option>
          {servers.map((s) => <option key={s.id} value={s.id} disabled={!fits(s)}>
            {s.name} · {s.status !== 'online' ? s.status : s.draining ? 'draining' : s.free_units === null ? 'room' : `${s.free_units} units free`}
          </option>)}
        </select>
      </label>
    </div>
    <p className="hint" role="status" aria-label="Price preview">
      {price > 0
        ? <><strong>{formatMicros(price * value.units, data.currency)}</strong> per hour, about <strong>{formatMicros(price * value.units * HOURS_PER_MONTH, data.currency)}</strong> per month ({value.units} × {formatMicros(price, data.currency)} per unit-hour). </>
        : <>No charge per unit in {pool?.name ?? 'this pool'}. </>}
      Billed for as long as the service exists, running or stopped.
      {perContainer && <> The memory and CPU are shared equally by the {containers !== undefined && containers > 1 ? `${containers} containers` : 'containers'} of the Compose file, one container per service.</>}
      {plan && <> Plan <strong>{plan.name}</strong>: {used} of {plan.max_units} units in use{server ? `, on ${server.name}` : ''}.</>}
    </p>
    {tooSmall && <p className="state warn" role="alert">
      This application needs at least {recommendedUnits} {recommendedUnits === 1 ? 'unit' : 'units'} ({formatMemory(recommendedUnits! * RESOURCE_UNIT_MB)})
      {containers !== undefined && containers > 1 ? ` for its ${containers} containers` : ''}; with {value.units} {value.units === 1 ? 'unit' : 'units'} its containers may run out of memory and be killed.
    </p>}
    {overQuota && <p className="state error" role="alert">Quota full: your plan has {left} {left === 1 ? 'unit' : 'units'} left and this asks for {value.units}. Scale another service down, delete one, or ask for a larger plan.</p>}
    {servicesLeft !== undefined && servicesLeft <= 0 && <p className="state error" role="alert">Quota full: your plan allows {plan?.max_services} services and all are in use.</p>}
    {blocked && <p className="state error" role="alert">The credit limit of your account is reached. New resources cannot be reserved until a payment is recorded.</p>}
    {!overQuota && noRoom && pools.length > 0 && <p className="state error" role="alert">No server in {pool ? pool.name : 'your pools'} has {value.units} free units right now.</p>}
  </fieldset>;
}
