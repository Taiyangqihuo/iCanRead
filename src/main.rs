mod dbc;
mod decode;
#[allow(dead_code)]
mod error;
#[allow(dead_code)]
mod frame;
mod readers;
mod synced_chart;
mod time;
mod ui;

use crate::ui::ui;

fn main() {
    ui();
}
