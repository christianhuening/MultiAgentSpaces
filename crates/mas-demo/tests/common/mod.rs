/// Makes two tests of each function: one for the world in Python and one for that in Go.
macro_rules! in_each_language {
    ($($test:ident),* $(,)?) => {
        mod python {
            $(#[tokio::test]
            async fn $test() {
                super::$test(mas_demo::Language::Python).await
            })*
        }
        mod go {
            $(#[tokio::test]
            async fn $test() {
                super::$test(mas_demo::Language::Go).await
            })*
        }
    };
}
