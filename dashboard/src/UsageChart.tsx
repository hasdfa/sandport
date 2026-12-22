import { ChartPalette, TimeseriesChart } from '@cloudflare/kumo/components/chart';
import { LineChart } from 'echarts/charts';
import { AriaComponent, BrushComponent, GridComponent, ToolboxComponent, TooltipComponent } from 'echarts/components';
import * as echarts from 'echarts/core';
import { CanvasRenderer } from 'echarts/renderers';
import { useState } from 'react';
import { count } from './format';

echarts.use([LineChart, GridComponent, TooltipComponent, BrushComponent, ToolboxComponent, AriaComponent, CanvasRenderer]);

interface Props {
  name: 'CPU' | 'Memory';
  timestamp: number;
  value: number;
  dark: boolean;
}

export default function UsageChart({ name, timestamp, value, dark }: Props) {
  const [points, setPoints] = useState<[number, number][]>([]);
  // Keep up to five minutes of the active sandbox's five-second readings.
  if (Number.isFinite(timestamp) && timestamp > (points.at(-1)?.[0] ?? 0)) {
    setPoints([...points.filter(([t]) => t > timestamp - 300_000).slice(-59), [timestamp, value]]);
  }
  const format = (n: number) => name === 'CPU' ? `${count(n)}%` : `${count(n)} MiB`;
  return (
    <TimeseriesChart
      echarts={echarts}
      data={[{ name, data: points, color: ChartPalette.categorical(0, dark) }]}
      loading={points.length < 2}
      height={144}
      isDarkMode={dark}
      xAxisTickCount={3}
      yAxisTickCount={2}
      yAxisMinInterval={name === 'CPU' ? 0.01 : 1}
      yAxisTickFormat={format}
      tooltipValueFormat={format}
      ariaDescription={`Recent ${name} usage, currently ${format(value)}`}
    />
  );
}
