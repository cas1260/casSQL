// Administração do servidor: propriedades, Monitor de Atividades, log, relatórios padrão, KILL e XEvent Profiler.
// Contrato (README): serverProperties(s, page?) activityMonitor(s) errorLogViewer(s, archive?) reportMenuItems(s, db?)
// standardReport(s, name, db?) killProcess(s, spid) xeventProfiler(s). Dono: ADMIN-SRV. Implementação em server-*.js.
export { serverProperties } from './server-props.js';
export { activityMonitor } from './server-monitor.js';
export { errorLogViewer, recycleErrorLog } from './server-log.js';
export { reportMenuItems, standardReport } from './server-report.js';
export { killProcess } from './server-proc.js';
export { xeventProfiler } from './server-profiler.js';
