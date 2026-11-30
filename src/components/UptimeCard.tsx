import { DynamicLineGraph } from './UIComponents';
import './UptimeCard.css';

interface UptimeCardProps {
  getStr: (key: string, fallback?: string) => string;
  getNum: (key: string) => number;
  className?: string;
}

export function UptimeCard({ getStr, getNum, className = '' }: UptimeCardProps) {
  const readings = [
    { key: 'cpu', label: 'CPU', value: getStr('PCPUPKG'), unit: 'W' },
    { key: 'gpu', label: 'GPU', value: getStr('PGPU1'), unit: 'W' },
    { key: 'fps', label: 'FPS', value: getStr('SRTSSFPS'), unit: '' },
  ];

  return (
    <section data-card-kind="history" className={`uptime-card ${className}`} aria-label="Uptime and history">
      <header className="uptime-card-header">
        <span className="uptime-card-title">UPTIME</span>
        <span className="font-digital uptime-card-time">{getStr('SUPTIME', '00:00:00')}</span>
      </header>
      <div className="uptime-card-readouts">
        {readings.map(({ key, label, value, unit }) => (
          <div key={key} className={`uptime-card-reading uptime-card-${key}`}>
            <span className="uptime-card-label"><i aria-hidden="true" />{label}</span>
            <span className="uptime-card-figure">
              <span className="font-digital">{value}</span>
              {unit && <small>{unit}</small>}
            </span>
          </div>
        ))}
      </div>
      <div className="uptime-card-graph">
        <DynamicLineGraph
          cpuPower={getNum('PCPUPKG')}
          gpuPower={getNum('PGPU1')}
          fps={getNum('SRTSSFPS')}
        />
      </div>
    </section>
  );
}
