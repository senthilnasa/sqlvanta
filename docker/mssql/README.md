SQL Server has no init-script hook. The integration tests create their own
objects; the sample database can be created with

    docker compose exec mssql /opt/mssql-tools18/bin/sqlcmd -C -U sa -P "$MSSQL_SA_PASSWORD" -i /dev/stdin < docker/mssql/01-sample.sql
