-- TOKOMOTIVE_ADMIN_PASSWORD must give a working password login, also when the
-- account named admin was created for Single sign-on only.
DROP TRIGGER legacy_admin_insert;
DROP TRIGGER legacy_admin_update;
CREATE TRIGGER legacy_admin_insert AFTER INSERT ON settings WHEN NEW.key='admin_password_hash'
 BEGIN
  INSERT INTO admin_accounts(username,password_hash,role) VALUES('admin',NEW.value,'owner')
   ON CONFLICT(username) DO UPDATE SET password_hash=excluded.password_hash,role='owner',local_login=1;
 END;
CREATE TRIGGER legacy_admin_update AFTER UPDATE OF value ON settings
 WHEN NEW.key='admin_password_hash' AND OLD.value!=NEW.value
 BEGIN
  INSERT INTO admin_accounts(username,password_hash,role) VALUES('admin',NEW.value,'owner')
   ON CONFLICT(username) DO UPDATE SET password_hash=excluded.password_hash,role='owner',local_login=1;
 END;
