use image::GenericImageView;
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let img = image::open("resource/bandmix.ico")?;
    // ICO files can have multiple images. image-rs usually opens the first one.
    img.save("resource/bandmix.png")?;
    println!("Converted bandmix.ico to bandmix.png");
    Ok(())
}
