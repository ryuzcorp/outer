import { defineConfig } from "void/config";

export default defineConfig({
  cloudflare: {
    name: "fixture-app",
    d1_databases: [
      {
        binding: "DB",
        database_id: "local",
        database_name: "app-db",
        migrations_dir: "db/migrations",
      },
    ],
    r2_buckets: [{ binding: "PICS", bucket_name: "pics" }],
    // vice:bindings — add_example inserts bindings above this line
  },
});
