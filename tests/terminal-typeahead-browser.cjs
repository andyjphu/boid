// Checks local echo of typed keys (typeahead). Run against terminal_latency_fixture
// (BOID_FIXTURE_TOKEN_FILE), or any isolated server with BOID_TEST_TOKEN.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {chromium} = require(process.env.BOID_PLAYWRIGHT || 'playwright');
const url = process.env.BOID_TEST_URL || 'http://127.0.0.1:17836';
(async () => {
  const browser = await chromium.launch({headless:true});
  let page;
  try {
    page = await browser.newPage({viewport:{width:1400,height:900}});
    const errors=[];page.on('pageerror',error=>errors.push(error.message));
    if(process.env.BOID_FIXTURE_TOKEN_FILE){
      const token=fs.readFileSync(process.env.BOID_FIXTURE_TOKEN_FILE,'utf8').trim();
      await page.context().addCookies([{name:'boid_fixture_token',value:token,url}]);
      await page.goto(url);
    }else await page.goto(`${url}/#token=${process.env.BOID_TEST_TOKEN}`);
    await page.waitForFunction(()=>typeof terminals!=='undefined' && catalogReady);
    await page.evaluate(()=>{
      const Original=window.Terminal;
      window.Terminal=class extends Original {constructor(options){super(options);window.testTerminal=this;}};
    });
    await page.locator('#add-terminal').click();
    await page.locator('.terminal-host').click();
    await page.waitForFunction(()=>window.testTerminal && !testTerminal.options.disableStdin);
    await page.locator('.terminal-host .xterm-helper-textarea').focus();
    await page.evaluate(()=>{
      window.line=()=>{const b=testTerminal.buffer.active;return b.getLine(b.baseY+b.cursorY)?.translateToString(true)||'';};
      window.predicted=()=>[...document.querySelectorAll('.terminal-prediction')].map(node=>node.textContent).join('');
      window.cursor=()=>{const b=testTerminal.buffer.active;return [b.baseY+b.cursorY,b.cursorX];};
    });
    await page.keyboard.type("exec env PS1='fixture> ' /bin/sh -i");
    await page.keyboard.press('Enter');
    await page.waitForFunction(()=>line().trim()==='fixture>');
    // Echo every key 400 ms late, as over a slow link; q exits without echoing.
    await page.keyboard.type(`python3 -c "import sys,time,tty; tty.setraw(0); [(time.sleep(.4), sys.stdout.write(c), sys.stdout.flush()) for c in iter(lambda: sys.stdin.read(1), 'q')]"`);
    await page.keyboard.press('Enter');
    await page.waitForTimeout(800);
    // No prediction before the program has proven it echoes.
    await page.keyboard.press('a');
    assert.equal(await page.evaluate(()=>predicted()),'');
    await page.waitForFunction(()=>line().endsWith('a'));
    // Trusted: the next key shows at once, exactly where the echo will land.
    const before=await page.evaluate(()=>cursor());
    await page.keyboard.press('b');
    assert.equal(await page.evaluate(()=>predicted()),'b');
    const placed=await page.evaluate(()=>{const node=document.querySelector('.terminal-prediction');return [Number(node.dataset.y),Number(node.dataset.x)];});
    assert.deepEqual(placed,before);
    await page.waitForFunction(()=>line().endsWith('ab') && predicted()==='');
    await page.keyboard.type('cd');
    assert.equal(await page.evaluate(()=>predicted()),'cd');
    await page.waitForFunction(()=>line().endsWith('abcd') && predicted()==='');
    // A key that never echoes expires, and predictions stay off afterwards.
    await page.keyboard.press('q');
    assert.equal(await page.evaluate(()=>predicted()),'q');
    await page.waitForFunction(()=>predicted()==='' && document.querySelectorAll('.terminal-prediction-cursor').length===0,null,{timeout:3000});
    await page.waitForFunction(()=>line().includes('fixture>'));
    await page.keyboard.press('z');
    assert.equal(await page.evaluate(()=>predicted()),'');
    assert.deepEqual(errors,[]);
    console.log('terminal typeahead: ok');
  }finally{
    if(page){
      const response=await page.request.get(url+'/api/terminals').catch(()=>null);
      if(response?.ok())for(const terminal of await response.json())await page.request.delete(url+'/api/terminals/'+terminal.id).catch(()=>{});
    }
    await browser.close();
  }
})().catch(error=>{console.error(error);process.exitCode=1;});
