import { useEffect, useState } from 'react';
import { BrowserRouter, Navigate, Route, Routes, useNavigate } from 'react-router-dom';
import { Layout } from './components/Layout';
import { ToastProvider } from './components/Toast';
import { clearSession, getToken, setUnauthorizedHandler } from './lib/api';
import { Login } from './pages/Login';
import { Overview } from './pages/Overview';
import { Clients } from './pages/Clients';
import { Tunnels } from './pages/Tunnels';
import { Certs } from './pages/Certs';
import { SettingsPage } from './pages/Settings';
import { Logs } from './pages/Logs';

export default function App() {
  return (
    <BrowserRouter>
      <ToastProvider>
        <AppRoutes />
      </ToastProvider>
    </BrowserRouter>
  );
}

function AppRoutes() {
  const navigate = useNavigate();
  const [authed, setAuthed] = useState<boolean>(() => !!getToken());

  // 统一 401：清会话并回到登录页
  useEffect(() => {
    setUnauthorizedHandler(() => {
      setAuthed(false);
      navigate('/login', { replace: true });
    });
    return () => setUnauthorizedHandler(null);
  }, [navigate]);

  const logout = () => {
    clearSession();
    setAuthed(false);
    navigate('/login', { replace: true });
  };

  return (
    <Routes>
      <Route
        path="/login"
        element={authed ? <Navigate to="/" replace /> : <Login onSuccess={() => setAuthed(true)} />}
      />
      <Route element={authed ? <Layout onLogout={logout} /> : <Navigate to="/login" replace />}>
        <Route index element={<Overview />} />
        <Route path="clients" element={<Clients />} />
        <Route path="tunnels" element={<Tunnels />} />
        <Route path="certs" element={<Certs />} />
        <Route path="settings" element={<SettingsPage />} />
        <Route path="logs" element={<Logs />} />
      </Route>
      <Route path="*" element={<Navigate to={authed ? '/' : '/login'} replace />} />
    </Routes>
  );
}
