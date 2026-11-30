//! 入口：子命令分派。

mod bridge;
mod config;
mod ilink;
mod outbound;
mod render;
mod state;
mod turn;

use std::process::ExitCode;

const USAGE: &str = "\
用法: weixin-channel <子命令>

子命令:
  login    扫码配对一个 ClawBot，凭证写入状态目录
  run      长轮询微信消息并驱动 ys-coding-agent
  status   打印当前登录与白名单状态
  allow    把微信用户加入白名单
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    match cmd {
        "login" => {
            eprintln!("login: 尚未实现");
            ExitCode::SUCCESS
        }
        "run" => {
            eprintln!("run: 尚未实现");
            ExitCode::SUCCESS
        }
        "status" => {
            eprintln!("status: 尚未实现");
            ExitCode::SUCCESS
        }
        "allow" => {
            eprintln!("allow: 尚未实现");
            ExitCode::SUCCESS
        }
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("未知子命令：{other}");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
