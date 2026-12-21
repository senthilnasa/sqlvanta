-- Sample schema used by the integration tests and the demo.
CREATE TABLE IF NOT EXISTS teams (
  id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(100) NOT NULL UNIQUE
) ENGINE=InnoDB;
CREATE TABLE IF NOT EXISTS users (
  id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  team_id INT UNSIGNED NULL,
  email VARCHAR(200) NOT NULL,
  full_name VARCHAR(200) NULL,
  score DECIMAL(10,2) NOT NULL DEFAULT 0,
  created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE KEY ux_users_email (email),
  CONSTRAINT fk_users_team FOREIGN KEY (team_id) REFERENCES teams (id) ON DELETE SET NULL
) ENGINE=InnoDB;
INSERT INTO teams (name) VALUES ('Platform'), ('Data'), ('Design');
INSERT INTO users (team_id, email, full_name, score) VALUES
  (1, 'ada@example.com', 'Ada Lovelace', 98.5),
  (2, 'alan@example.com', 'Alan Turing', 97.25),
  (NULL, 'grace@example.com', 'Grace Hopper', 99.0);
CREATE OR REPLACE VIEW team_sizes AS
  SELECT t.name, COUNT(u.id) AS members FROM teams t LEFT JOIN users u ON u.team_id = t.id GROUP BY t.name;
