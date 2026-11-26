import React from 'react';
import { createRoot } from 'react-dom/client';
import './styles.css';
import App from './App';

if (typeof document !== 'undefined') {
  const favicon = document.createElement('link');
  favicon.rel = 'icon';
  favicon.href = new URL('../../assets/_png/logo_64.png', import.meta.url).href;
  document.head.append(favicon);

  createRoot(document.getElementById('root')!).render(
    <React.StrictMode>
      <App />
    </React.StrictMode>,
  );
}
