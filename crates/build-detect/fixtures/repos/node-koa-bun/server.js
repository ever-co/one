const Koa = require('koa');
new Koa().use(c => { c.body = 'ok'; }).listen(process.env.PORT || 3000);
