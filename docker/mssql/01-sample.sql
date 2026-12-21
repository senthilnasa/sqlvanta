IF DB_ID('sqlvanta_demo') IS NULL CREATE DATABASE sqlvanta_demo;
GO
USE sqlvanta_demo;
GO
IF OBJECT_ID('dbo.users') IS NULL BEGIN
  CREATE TABLE dbo.teams (id INT IDENTITY PRIMARY KEY, name NVARCHAR(100) NOT NULL UNIQUE);
  CREATE TABLE dbo.users (
    id INT IDENTITY PRIMARY KEY,
    team_id INT NULL REFERENCES dbo.teams (id) ON DELETE SET NULL,
    email NVARCHAR(200) NOT NULL UNIQUE,
    full_name NVARCHAR(200) NULL,
    score DECIMAL(10,2) NOT NULL DEFAULT 0,
    created_at DATETIME2 NOT NULL DEFAULT SYSUTCDATETIME()
  );
  INSERT INTO dbo.teams (name) VALUES ('Platform'), ('Data'), ('Design');
  INSERT INTO dbo.users (team_id, email, full_name, score) VALUES
    (1, 'ada@example.com', 'Ada Lovelace', 98.5), (2, 'alan@example.com', 'Alan Turing', 97.25), (NULL, 'grace@example.com', 'Grace Hopper', 99.0);
END
GO
