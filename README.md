# alpaca-bot

仅支持 Alpaca Paper。PowerShell 在项目根目录执行一次 `Copy-Item .env.example .env`，在本地编辑 .env 填入 Paper 的 APCA_API_KEY_ID 和 APCA_API_SECRET_KEY。已有环境变量优先，检查 DRY_RUN=true。不要提交或发送密钥。

```powershell
cargo test
cargo run -- --check
cargo run -- --once
cargo run -- --daemon
```

--check 只读账户、时钟和持仓。--once 执行一轮。--daemon 默认每轮结束后等待 900 秒（POLL_INTERVAL_SECS 允许 60 到 86400），Ctrl+C 请求退出。

开市且 SPY、SGOV 的 IEX 分钟线在五分钟内、没有 SGOV 持仓时，记录 10 美元 SGOV 买入候选。SPY 仅作行情检查。DRY_RUN=false 会实际发送模拟市价日单。只运行一个实例，按交易日固定 client_order_id 并先查询订单，遇到超时先核对订单状态。无自动卖出或撤单。

账户须 ACTIVE、未禁止交易、现金充足。MAX_ORDER_USD 默认 25。上日权益减当前权益达到 MAX_DAILY_LOSS_USD（默认 50）时停止新单，不保证限制最终损失。两个 URL 只接受模板原值。

## mybot-vm（Debian x86_64）

Windows 安装 Docker Desktop 并启用 Linux 容器后执行，替换 SSH 别名为已配置的主机。

```powershell
rustup target add x86_64-unknown-linux-musl
cargo install cross --locked
cross build --locked --release --target x86_64-unknown-linux-musl
ssh mybot-vm 'mkdir -p ~/alpaca && chmod 700 ~/alpaca'
scp target/x86_64-unknown-linux-musl/release/alpaca-bot mybot-vm:alpaca/
scp .env.example mybot-vm:alpaca/
ssh mybot-vm
```

在 VM 上用普通用户执行，首次配置时填 Paper 密钥并保持预演。

```sh
cd ~/alpaca
chmod 700 alpaca-bot
umask 077
cp -n .env.example .env
nano .env
./alpaca-bot --check && ./alpaca-bot --once
./alpaca-bot --daemon
```
