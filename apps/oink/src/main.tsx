import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import 'oink-ui/styles.css';
import './app.css';
import { StartupWindow } from './window/StartupPanel';
import { App } from './App';
import { flushDragCommits } from './settings/dragCommit';
import { inTauri } from './api/transport';
import { shell } from './api/client';
import { agent, start, waitForStartup } from './api/store';
import { setLanguage } from './i18n';
import type { Language } from './i18n';
declare global {
  interface Window { __OINK_STARTUP_LANGUAGE__?: Language }
}
const settingsPreview=import.meta.env.DEV && new URLSearchParams(location.search).get('fixture')==='settings';
const preview=import.meta.env.DEV && new URLSearchParams(location.search).get('fixture')==='screen-groups';
const hotkeyPreview=import.meta.env.DEV && new URLSearchParams(location.search).get('fixture')==='profile-hotkeys';
if (new URLSearchParams(location.search).get('view') === 'viewer') {
 void import('./window-share/ViewerApp').then(({ ViewerApp }) => createRoot(document.getElementById('root')!).render(<ViewerApp/>));
} else if (import.meta.env.DEV && !inTauri && new URLSearchParams(location.search).get('fixture') === 'viewer') {
 setLanguage(new URLSearchParams(location.search).get('lang') ?? 'en');
 void import('./window-share/ViewerApp').then(({ ViewerPreview }) => createRoot(document.getElementById('root')!).render(<ViewerPreview/>));
} else if (import.meta.env.DEV && !inTauri && new URLSearchParams(location.search).get('fixture') === 'sharing') {
 void import('./SharingPreview').then(({ SharingPreview }) => createRoot(document.getElementById('root')!).render(<StrictMode><SharingPreview/></StrictMode>));
} else if (import.meta.env.DEV && new URLSearchParams(location.search).get('fixture') === 'display') {
 void import('./window-share/DisplayPreview').then(({ DisplayPreview }) => createRoot(document.getElementById('root')!).render(<StrictMode><DisplayPreview/></StrictMode>));
} else if(hotkeyPreview) {
 void import('./arrange/ProfileHotkeyPreview').then(({ProfileHotkeyPreview})=>createRoot(document.getElementById('root')!).render(<StrictMode><ProfileHotkeyPreview/></StrictMode>));
} else if(settingsPreview) {
 void import('./settings/SettingsPreview').then(({SettingsPreview})=>createRoot(document.getElementById('root')!).render(<StrictMode><SettingsPreview/></StrictMode>));
} else if(preview) {
 void import('./arrange/GroupPreview').then(({GroupPreview})=>createRoot(document.getElementById('root')!).render(<StrictMode><GroupPreview/></StrictMode>));
} else {
 // Resolve the route, platform and preferences before React's first render.
 // start() subscribes before querying, preserving events during initial load.
 const view = new URLSearchParams(location.search).get('view') ?? 'main';
 const root = createRoot(document.getElementById('root')!);
 void (async () => {
  if (view === 'main') await waitForStartup(status => {
    if (window.__OINK_STARTUP_LANGUAGE__) setLanguage(window.__OINK_STARTUP_LANGUAGE__);
    root.render(<StartupWindow status={status}/>);
  });
  await start(view);
  if (view === 'main' && inTauri) {
    const { getCurrentWindow } = await import('@tauri-apps/api/window');
    await getCurrentWindow().onCloseRequested(async event => {
      event.preventDefault();
      await flushDragCommits();
      await shell.close();
    });
  }
  const preferences = agent.get().localPreferences;
  if (preferences) setLanguage(preferences.ui_language);
  root.render(<StrictMode><App /></StrictMode>);
 })();
}
