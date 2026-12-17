import { useId, useState } from 'react';
import { ChevronDown } from 'lucide-react';
import type { Runtime } from './types';
import { DEFAULT_IMAGE_SIZE, IMAGE_MAX, IMAGE_MIN, imageHeight, imageSize, matchingRatio, ratios, reducedRatio, validDimension, type ImageRatio } from './imageSize';

const options = Array.from({ length: IMAGE_MAX / 64 }, (_, i) => (i + 1) * 64);

function Dimension({ label, value, onChange }: { label: string; value: number; onChange: (value: number) => void }) {
  const id = useId();
  return <div className="image-dimension">
    <label htmlFor={id}>{label}</label>
    <input id={id} type="number" inputMode="numeric" min={IMAGE_MIN} max={IMAGE_MAX} step={1}
      value={value || ''} aria-invalid={!validDimension(value)}
      onChange={event => onChange(Number(event.target.value))} />
    <span aria-hidden="true">px</span>
    <div className="image-dimension-menu">
      <ChevronDown aria-hidden="true" size={15} />
      <select aria-label={'选择图片' + label + '度'} value={options.includes(value) ? value : ''}
        onChange={event => onChange(Number(event.target.value))}>
        <option value="" disabled hidden>选择尺寸</option>
        {options.map(n => <option key={n} value={n}>{n} px</option>)}
      </select>
    </div>
  </div>;
}

export function ImageSizeFields({ runtime, onChange }: { runtime: Runtime; onChange: (runtime: Runtime) => void }) {
  const { width, height } = imageSize(runtime);
  const [custom, setCustom] = useState(false);
  const ratio = custom ? 'custom' : matchingRatio(width, height);
  const valid = validDimension(width) && validDimension(height);

  function resize(width: number, height: number) {
    setCustom(false);
    const next = { ...runtime, width, height };
    delete next.size;
    onChange(next);
  }

  function chooseRatio(value: ImageRatio | 'custom') {
    if (value === 'custom') { setCustom(true); return; }
    const [x, y] = value.split(':').map(Number);
    const length = Math.max(validDimension(width) ? width : DEFAULT_IMAGE_SIZE.width, Math.ceil(IMAGE_MIN * x / y));
    resize(length, imageHeight(length, value));
  }

  return <div className="image-geometry">
    <label>图片比例
      <select value={ratio} onChange={event => chooseRatio(event.target.value as ImageRatio | 'custom')}>
        <option value="custom">自定义</option>
        {ratios.map(r => <option key={r} value={r}>{r}</option>)}
      </select>
    </label>
    <div role="group" aria-label="图片尺寸">
      <div className="image-size-title">图片尺寸
        {valid && ratio === 'custom' && <span>实际比例 {reducedRatio(width, height)}</span>}
      </div>
      <div className="image-dimensions">
        <Dimension label="长" value={width} onChange={n => resize(n, height)} />
        <span aria-hidden="true">×</span>
        <Dimension label="宽" value={height} onChange={n => resize(width, n)} />
      </div>
      {!valid && <small role="alert" className="warning">长和宽需为 {IMAGE_MIN} 到 {IMAGE_MAX} 之间的整数像素。</small>}
    </div>
  </div>;
}
