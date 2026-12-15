/**
 * EasyUI source component, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/Loader.tsx
 * Revision: f7193ce6f96d38fb39734c0ed8be43567a7eee4a
 * Adaptations are recorded in ./upstream.json.
 */
'use client';

import React from 'react';
import { motion, useReducedMotion } from 'framer-motion';
import { cn } from './utils';

export interface LoaderProps extends React.HTMLAttributes<HTMLDivElement> {
  /** Size of the loader in pixels. Default is 32. */
  size?: number;
  /** Visual animation style variant. Default is 'arc'. */
  variant?: 'arc' | 'dots' | 'line' | 'rings';
  /** Optional accessible text label. */
  label?: string;
  /** Force reduced motion if true. */
  reduceMotion?: boolean;
  /** Custom stroke / fill color. Default inherits or neutral. */
  color?: string;
  /** Elysian extension: determinate percentage (0–100) for the line variant. */
  value?: number;
  /** Elysian extension: let the line variant span its container instead of size * 2. */
  fluid?: boolean;
}

export const Loader: React.FC<LoaderProps> = ({
  size = 32,
  variant = 'arc',
  label = 'Loading...',
  reduceMotion = false,
  color = 'currentColor',
  value,
  fluid = false,
  className,
  ...props
}) => {
  const prefersReduced = useReducedMotion();
  const still = reduceMotion || prefersReduced === true;
  const percent = value === undefined || !Number.isFinite(value) ? undefined : Math.max(0, Math.min(100, value));
  const line = variant === 'line';
  const determinate = line && percent !== undefined;
  const role = props.role ?? (determinate ? 'progressbar' : 'status');
  const stroke = color !== 'currentColor' ? color : undefined;

  return (
    <div
      {...props}
      data-easyui="loader"
      role={role}
      aria-busy={props['aria-busy'] ?? (role === 'status' ? true : undefined)}
      aria-label={props['aria-label'] ?? (label || undefined)}
      aria-valuemin={props['aria-valuemin'] ?? (determinate ? 0 : undefined)}
      aria-valuemax={props['aria-valuemax'] ?? (determinate ? 100 : undefined)}
      aria-valuenow={props['aria-valuenow'] ?? (determinate ? percent : undefined)}
      className={cn(
        'relative text-fg',
        line
          ? fluid ? 'block w-full' : 'inline-flex'
          : 'inline-flex flex-col items-center justify-center gap-2',
        className,
      )}
    >
      {/* 1. Rotating Arc Variant */}
      {variant === 'arc' && (
        <div style={{ width: size, height: size }} className="relative flex items-center justify-center">
          <svg
            className={cn('w-full h-full', !still && 'animate-spin motion-reduce:animate-none')}
            style={{ animationDuration: '2.5s' }}
            viewBox="0 0 40 40"
            fill="none"
            xmlns="http://www.w3.org/2000/svg"
          >
            <circle
              cx="20"
              cy="20"
              r="16"
              strokeWidth="3"
              className="stroke-line opacity-60"
            />
            <motion.circle
              cx="20"
              cy="20"
              r="16"
              strokeWidth="3"
              strokeLinecap="round"
              strokeDasharray="100"
              strokeDashoffset="65"
              className="stroke-current"
              style={stroke ? { stroke } : undefined}
            />
          </svg>
        </div>
      )}

      {/* 2. Breathing Dots Variant */}
      {variant === 'dots' && (
        <div
          style={{ width: size * 1.5, height: size * 0.4 }}
          className="flex items-center justify-center gap-1.5"
        >
          {[0, 1, 2].map((i) => (
            <motion.span
              key={i}
              className="rounded-full bg-current"
              style={{
                width: Math.max(4, size * 0.18),
                height: Math.max(4, size * 0.18),
                backgroundColor: stroke,
              }}
              animate={still ? { opacity: 0.6, scale: 1 } : { scale: [0.8, 1.25, 0.8], opacity: [0.3, 1, 0.3] }}
              transition={still ? { duration: 0 } : { duration: 1.4, repeat: Infinity, delay: i * 0.22, ease: 'easeInOut' }}
            />
          ))}
        </div>
      )}

      {/* 3. Sliding Line Variant */}
      {line && (
        <div
          style={{
            ...(fluid ? {} : { width: size * 2 }),
            height: Math.max(3, size * 0.08),
          }}
          className={cn('relative overflow-hidden rounded-full bg-panel-line', fluid && 'w-full')}
        >
          {percent !== undefined ? (
            <motion.div
              className="absolute inset-y-0 left-0 rounded-full bg-current"
              initial={false}
              animate={{ width: `${percent}%` }}
              transition={still ? { duration: 0 } : { duration: 0.35, ease: [0.32, 0.72, 0, 1] }}
              style={{ backgroundColor: stroke }}
            />
          ) : (
            <motion.div
              className="absolute top-0 bottom-0 rounded-full bg-current"
              style={{ width: '35%', backgroundColor: stroke }}
              animate={still ? { left: '32.5%' } : { left: ['-35%', '100%'] }}
              transition={still ? { duration: 0 } : { duration: 1.8, repeat: Infinity, ease: [0.4, 0, 0.2, 1] }}
            />
          )}
        </div>
      )}

      {/* 4. Concentric Expanding Rings Variant */}
      {variant === 'rings' && (
        <div style={{ width: size, height: size }} className="relative flex items-center justify-center">
          {[0, 1].map((i) => (
            <motion.span
              key={i}
              className="absolute inset-0 rounded-full border border-current"
              style={stroke ? { borderColor: stroke } : undefined}
              animate={still ? { scale: 0.75, opacity: 0.5 } : { scale: [0.6, 1.15], opacity: [0.8, 0] }}
              transition={still ? { duration: 0 } : { duration: 2.2, repeat: Infinity, delay: i * 0.9, ease: 'easeOut' }}
            />
          ))}
          <span
            className="rounded-full bg-current"
            style={{
              width: Math.max(4, size * 0.2),
              height: Math.max(4, size * 0.2),
              backgroundColor: stroke,
            }}
          />
        </div>
      )}

      {!!label && <span className="sr-only">{label}</span>}
    </div>
  );
};
