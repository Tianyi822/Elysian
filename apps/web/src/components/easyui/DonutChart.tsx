/**
 * EasyUI source component, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/DonutChart.tsx
 * Adaptations are recorded in ./upstream.json.
 */

const pt = (cxp: number, cyp: number, r: number, a: number) => ({
  x: cxp + r * Math.sin(a),
  y: cyp - r * Math.cos(a),
});

function arcPath(cxp: number, cyp: number, r: number, a0: number, a1: number) {
  const p0 = pt(cxp, cyp, r, a0);
  const p1 = pt(cxp, cyp, r, a1);
  return `M${p0.x.toFixed(2)} ${p0.y.toFixed(2)}A${r} ${r} 0 ${a1 - a0 > Math.PI ? 1 : 0} 1 ${p1.x.toFixed(2)} ${p1.y.toFixed(2)}`;
}

/** EasyUI's semi variant with one static fill above the track. The caller shows the value as text. */
export function DonutUsage({ percent, className }: { percent?: number; className?: string }) {
  const diameter = 120;
  const thickness = 8;
  const grow = thickness + 6;
  const radius = diameter / 2 - grow / 2 - 1;
  const centreX = diameter / 2;
  const centreY = radius + grow / 2 + 1;
  const pad = 3.5 / radius + thickness / 2 / radius;
  const start = -Math.PI / 2 + pad;
  const end = Math.PI / 2 - pad;

  return (
    <svg data-easyui="donut-chart" aria-hidden="true" className={className}
      viewBox={`0 0 ${diameter} ${Math.round(radius + grow + 3)}`}
      fill="none" strokeWidth={thickness} strokeLinecap="round">
      <path d={arcPath(centreX, centreY, radius, start, end)} className="stroke-line" />
      {percent !== undefined && percent > 0 && <path
        d={arcPath(centreX, centreY, radius, start, start + (end - start) * percent / 100)}
        className="stroke-accent"
      />}
    </svg>
  );
}
