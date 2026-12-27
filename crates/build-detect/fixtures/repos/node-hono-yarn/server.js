const { serve } = require('@hono/node-server');
const { Hono } = require('hono');
serve({ fetch: new Hono().get('/', c => c.text('ok')).fetch, port: Number(process.env.PORT || 3000) });
