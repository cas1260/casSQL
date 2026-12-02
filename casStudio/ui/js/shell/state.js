// Estado compartilhado entre os módulos da casca (preenchido por app.js).
export const S = {
  dock: null,          // API dos painéis (dock.js)
  info: null,          // resposta de /api/startup
  toolbars: null,      // {standard, sqlEditor, refresh()}
  fullscreen: false,
  lastStatus: new Map(),  // Document → último 'query-status'
  lastCursor: null,       // último 'query-cursor'
  lastFocus: null,        // último elemento com foco fora de menus (para Recortar/Copiar/Colar)
};
