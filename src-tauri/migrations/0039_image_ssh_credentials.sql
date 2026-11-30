CREATE TABLE image_ssh_credentials (
    image_id TEXT PRIMARY KEY REFERENCES images(id) ON DELETE CASCADE,
    username TEXT NOT NULL,
    password TEXT
);
