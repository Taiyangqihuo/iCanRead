mod dbc;
mod decode;
#[allow(dead_code)]
mod error;
#[allow(dead_code)]
mod frame;
#[allow(dead_code)]
mod readers;
mod synced_chart;
mod ui;

use crate::ui::ui;

fn main() {
    ui();
}
