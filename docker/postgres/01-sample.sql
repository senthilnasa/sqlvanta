CREATE TABLE IF NOT EXISTS teams (
  id SERIAL PRIMARY KEY,
  name VARCHAR(100) NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS users (
  id SERIAL PRIMARY KEY,
  team_id INT NULL REFERENCES teams (id) ON DELETE SET NULL,
  email VARCHAR(200) NOT NULL UNIQUE,
  full_name VARCHAR(200),
  score NUMERIC(10,2) NOT NULL DEFAULT 0,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
INSERT INTO teams (name) VALUES ('Platform'), ('Data'), ('Design');
INSERT INTO users (team_id, email, full_name, score) VALUES
  (1, 'ada@example.com', 'Ada Lovelace', 98.5),
  (2, 'alan@example.com', 'Alan Turing', 97.25),
  (NULL, 'grace@example.com', 'Grace Hopper', 99.0);
CREATE OR REPLACE VIEW team_sizes AS
  SELECT t.name, COUNT(u.id) AS members FROM teams t LEFT JOIN users u ON u.team_id = t.id GROUP BY t.name;
