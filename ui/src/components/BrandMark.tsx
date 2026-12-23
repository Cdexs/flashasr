import React from 'react';

interface BrandMarkProps {
  size?: 'sm' | 'lg';
}

/**
 * Official flashasr brand mark matching scripts/make_icon.py:
 * 4 rounded vertical soundwave bars transitioning into 3 horizontal text lines.
 */
export const BrandMark: React.FC<BrandMarkProps> = ({ size = 'sm' }) => {
  const iconPx = size === 'lg' ? 40 : 22;
  return (
    <span className={`brand-mark brand-mark-${size}`} aria-hidden="true">
      <svg width={iconPx} height={iconPx} viewBox="160 220 740 584" fill="#ffffff">
        <rect x="200" y="397" width="64" height="230" rx="32" />
        <rect x="296" y="277" width="64" height="470" rx="32" />
        <rect x="392" y="347" width="64" height="330" rx="32" />
        <rect x="488" y="427" width="64" height="170" rx="32" />
        <rect x="610" y="363" width="250" height="64" rx="32" />
        <rect x="610" y="480" width="250" height="64" rx="32" />
        <rect x="610" y="597" width="165" height="64" rx="32" />
      </svg>
    </span>
  );
};
