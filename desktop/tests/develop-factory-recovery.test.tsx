// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, test, vi } from 'vitest';
import { DevelopPlcProductionControls } from '../src/DevelopPlcProductionControls';
import { useDevelopFactory } from '../src/developFactory';

const idle = { phase: 'idle', arm_id: null, can_disarm: false, detail: null, stations: [] };
const fault = { ...idle, phase: 'faulted', detail: 'PLC 7 有一次写入结果待核对' };
const owner = {};

function Controls({ canConnect }: { canConnect: boolean }) {
  const factory = useDevelopFactory(owner, true);
  return <DevelopPlcProductionControls factory={factory} configs={[]} observation={null}
    canConnect={canConnect} canDisconnect={true} />;
}

afterEach(() => vi.unstubAllGlobals());

test('offers reconciliation for a pending PLC write only when allowed, then clears the fault', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  let finishReconciliation!: (status: typeof idle) => void;
  const invoke = vi.fn(async (method: string) => {
    if (method === 'develop.factory_status') return fault;
    if (method === 'develop.factory_reconcile_pending') {
      return new Promise<typeof idle>(resolve => { finishReconciliation = resolve; });
    }
    throw new Error(`unexpected RPC: ${method}`);
  });
  vi.stubGlobal('backend', { invoke });
  const container = document.createElement('div');
  const root = createRoot(container);
  const recoveryButton = () => Array.from(container.querySelectorAll('button'))
    .find(button => button.textContent === '确认现场正常并重置待核对状态');
  try {
    await act(async () => root.render(<Controls canConnect={false} />));
    expect(container.textContent).toContain(fault.detail);
    expect(recoveryButton()).toBeUndefined();

    await act(async () => root.render(<Controls canConnect />));
    expect(container.textContent).toContain('请确认现场 PLC 已处于待机状态后重置；原待核对日志会自动归档备份。');
    const button = recoveryButton();
    expect(button).toBeDefined();
    await act(async () => { button?.click(); button?.click(); });
    expect(invoke.mock.calls.filter(([method]) => method === 'develop.factory_reconcile_pending')).toHaveLength(1);
    expect(recoveryButton()).toBeUndefined();
    await act(async () => finishReconciliation(idle));
    expect(container.textContent).not.toContain(fault.detail);
    expect(recoveryButton()).toBeUndefined();
  } finally {
    await act(async () => root.unmount());
  }
});
